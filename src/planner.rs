use crate::{
    model::*,
    spatial::{Cell, Layer, Roads, cell},
    store::{Database, Record},
};
use chrono::Duration;
use std::collections::{BTreeMap, BTreeSet};

const HANDLING: Duration = Duration::minutes(5);
const BEAM_WIDTH: usize = 48;

type Site<'a> = (&'a str, &'a str); // shipper and warehouse code

#[derive(Clone, Copy)]
struct Endpoint<'a> {
    place: &'a Place,
    site: Option<Site<'a>>,
    cell: Cell,
}

fn resolve<'a>(db: &'a Database, owner: &'a str, location: &'a Location) -> Endpoint<'a> {
    let (place, site) = match location {
        Location::Place(place) => (place, None),
        Location::Warehouse { warehouse_id } => (
            &db.warehouses[owner][warehouse_id].place,
            Some((owner, warehouse_id.as_str())),
        ),
    };
    Endpoint {
        place,
        site,
        cell: cell(place.lng_lat),
    }
}

struct Job<'a> {
    booking: &'a Booking,
    pickup: Endpoint<'a>,
    dropoff: Endpoint<'a>,
}

struct Slot<'a> {
    id: &'a str,
    driver: &'a Driver,
    start: Time,
    end: Time,
    position: Point,
}

#[derive(Clone, Copy)]
struct Reservation<'a> {
    site: Site<'a>,
    start: Time,
    end: Time,
    pallets: f64,
}

// Occupancy can only increase at the beginning of a reservation. On
// conflict, no later start before the first release can fit this stop.
fn blocked_until(
    busy: &[Reservation],
    site: Site,
    start: Time,
    pallets: f64,
    capacity: f64,
) -> Option<Time> {
    let relevant = busy
        .iter()
        .filter(|r| r.site == site && r.start < start + HANDLING && r.end > start);
    for at in relevant.clone().map(|r| r.start.max(start)) {
        let mut occupied = pallets;
        let mut release = Time::MAX_UTC;
        for r in relevant.clone().filter(|r| r.start <= at && at < r.end) {
            occupied += r.pallets;
            release = release.min(r.end);
        }
        if exceeds(occupied, capacity) {
            return Some(release);
        }
    }
    None
}

#[derive(Clone, Copy)]
struct Visit {
    job: usize,
    kind: Handling,
}

#[derive(Clone, Default)]
struct Route<'a> {
    visits: Vec<Visit>,
    stops: Vec<Stop>,
    reservations: Vec<Reservation<'a>>,
    cost: u64,
}

struct Problem<'a> {
    roads: &'a Roads,
    jobs: Vec<Job<'a>>,
    slots: Vec<Slot<'a>>,
    vacancies: Layer<(Site<'a>, &'a Vacancy)>,
    committed: Vec<Reservation<'a>>,
}

impl<'a> Problem<'a> {
    fn build(
        db: &'a Database,
        roads: &'a Roads,
        now: Time,
        active: &BTreeMap<String, Vec<Trip>>,
    ) -> Self {
        let mut vacancies = Layer::new();
        for (owner, warehouses) in &db.warehouses {
            for (id, w) in warehouses {
                for v in &w.vacancies {
                    vacancies.insert(
                        cell(w.place.lng_lat),
                        v.starts_at,
                        ((owner.as_str(), id.as_str()), v),
                    );
                }
            }
        }

        let mut shifts = Layer::new();
        for (id, driver) in &db.drivers {
            for shift in &driver.availability {
                let mut start = shift.starts_at.max(now);
                let mut position = shift.start_place.lng_lat;
                if let Some(fix) = driver
                    .location
                    .iter()
                    .chain(db.last_stops.get(id))
                    .filter(|p| p.observed_at <= now && shift.contains(p.observed_at))
                    .max_by_key(|p| p.observed_at)
                {
                    position = fix.lng_lat;
                }
                if let Some(last) = active
                    .get(id)
                    .and_then(|ts| ts.last())
                    .and_then(|t| t.stops.last())
                    && last.departs_at >= start
                {
                    start = last.departs_at;
                    position = last.place.lng_lat;
                }
                if start < shift.ends_at {
                    shifts.insert(
                        cell(position),
                        start,
                        Slot {
                            id,
                            driver,
                            start,
                            end: shift.ends_at,
                            position,
                        },
                    );
                }
            }
        }

        // Keep published trips once loading has begun, including later pickups.
        let mut locked = BTreeSet::new();
        let mut committed = Vec::new();
        let by_id: BTreeMap<_, _> = db
            .orders
            .iter()
            .map(|r| (r.booking.id.as_str(), r))
            .collect();
        for trip in active.values().flatten() {
            for stop in &trip.stops {
                for a in &stop.actions {
                    locked.insert(a.booking_id.as_str());
                    let record = by_id[a.booking_id.as_str()];
                    let load = &record.booking.load;
                    let loc = match a.kind {
                        Handling::Load => &load.pickup,
                        Handling::Unload => &load.dropoff,
                    };
                    if let Location::Warehouse { warehouse_id } = loc {
                        committed.push(Reservation {
                            site: (&record.owner, warehouse_id),
                            start: stop.arrives_at,
                            end: stop.departs_at,
                            pallets: load.pallets,
                        });
                    }
                }
            }
        }

        let mut packages = Layer::new();
        for Record { owner, booking } in &db.orders {
            if booking.load.deliver_by <= now
                || locked.contains(booking.id.as_str())
                || started(booking, now)
            {
                continue;
            }
            let pickup = resolve(db, owner, &booking.load.pickup);
            let dropoff = resolve(db, owner, &booking.load.dropoff);
            packages.insert(
                pickup.cell,
                booking.load.ready_at,
                Job {
                    booking,
                    pickup,
                    dropoff,
                },
            );
        }
        let mut jobs: Vec<_> = packages.into_values().collect();
        jobs.sort_by_key(|job| job.booking.load.deliver_by);
        Self {
            roads,
            jobs,
            slots: shifts.into_values().collect(),
            vacancies,
            committed,
        }
    }

    fn endpoint(&self, v: Visit) -> Endpoint<'a> {
        let job = &self.jobs[v.job];
        match v.kind {
            Handling::Load => job.pickup,
            Handling::Unload => job.dropoff,
        }
    }

    // Search opening times and reservation releases, rather than rasterizing
    // long vacancy windows. A whole handling interval must fit in the window.
    fn reserve(
        &self,
        site: Site<'a>,
        cell: Cell,
        pallets: f64,
        earliest: Time,
        latest: Time,
        busy: &[Reservation<'a>],
    ) -> Option<Time> {
        let mut best = None;
        for &(key, window) in self.vacancies.through(cell, latest) {
            if key != site
                || window.ends_at <= earliest
                || exceeds(pallets, window.available_pallets)
            {
                continue;
            }
            let mut start = earliest.max(window.starts_at);
            while start + HANDLING <= latest.min(window.ends_at) {
                if let Some(release) =
                    blocked_until(busy, site, start, pallets, window.available_pallets)
                {
                    start = release;
                } else {
                    best = Some(best.unwrap_or(start).min(start));
                    break;
                }
            }
        }
        best
    }

    fn evaluate(
        &self,
        slot: &Slot,
        visits: Vec<Visit>,
        busy: &[Reservation<'a>],
    ) -> Option<Route<'a>> {
        let mut route = Route::default();
        let mut position = slot.position;
        let mut time = slot.start;
        let mut onboard = 0.0;
        let mut i = 0;
        while i < visits.len() {
            let point = self.endpoint(visits[i]);
            let (leg, cost) = self.roads.travel(position, point.place.lng_lat, time)?;
            time += Duration::seconds(leg.travel_seconds);
            route.cost += cost;
            let mut latest = slot.end;
            let mut actions = Vec::new();
            let mut handling = 0.0;
            // Coalesce consecutive operations at a site. A package always
            // has distinct pickup and delivery events, even at one address.
            while i < visits.len() {
                let v = visits[i];
                let next = self.endpoint(v);
                let b = self.jobs[v.job].booking;
                if point.place != next.place
                    || point.site != next.site
                    || actions.iter().any(|a: &Action| a.booking_id == b.id)
                {
                    break;
                }
                match v.kind {
                    Handling::Load => {
                        time = time.max(b.load.ready_at);
                        onboard += b.load.pallets;
                        if exceeds(onboard, slot.driver.capacity_pallets) {
                            return None;
                        }
                    }
                    Handling::Unload => {
                        latest = latest.min(b.load.deliver_by);
                        onboard = (onboard - b.load.pallets).max(0.0);
                    }
                }
                handling += b.load.pallets;
                actions.push(Action {
                    kind: v.kind,
                    booking_id: b.id.clone(),
                });
                i += 1;
            }
            if time + HANDLING > latest {
                return None;
            }
            if let Some(site) = point.site {
                time = self.reserve(site, point.cell, handling, time, latest, busy)?;
                route.reservations.push(Reservation {
                    site,
                    start: time,
                    end: time + HANDLING,
                    pallets: handling,
                });
            }
            position = point.place.lng_lat;
            let first = route.stops.is_empty();
            route.stops.push(Stop {
                id: String::new(),
                place: point.place.clone(),
                arrives_at: time,
                departs_at: time + HANDLING,
                actions,
                incoming_leg: (!first).then_some(leg),
            });
            time += HANDLING;
            route.cost += HANDLING.num_seconds() as u64;
        }
        route.visits = visits;
        Some(route)
    }

    // Each insertion preserves pickup-before-delivery for every booking.
    // Keep alternative assignments so an early cheap choice need not prevent
    // a later time-critical delivery. Bound the frontier for local execution.
    fn solve(&self) -> Vec<Route<'a>> {
        let mut plans = vec![Plan {
            routes: vec![Route::default(); self.slots.len()],
            missed: 0,
            cost: 0,
        }];
        for (j, job) in self.jobs.iter().enumerate() {
            let load = &job.booking.load;
            let mut next = Vec::new();
            for mut plan in plans {
                for (s, slot) in self.slots.iter().enumerate() {
                    if slot.end <= load.ready_at
                        || slot.start >= load.deliver_by
                        || exceeds(load.pallets, slot.driver.capacity_pallets)
                        || (load.chilled && slot.driver.truck_type != TruckType::Chilled)
                    {
                        continue;
                    }
                    let mut busy = self.committed.clone();
                    for (other, route) in plan.routes.iter().enumerate() {
                        if s != other {
                            busy.extend_from_slice(&route.reservations)
                        }
                    }
                    let old = &plan.routes[s];
                    let n = old.visits.len();
                    for p in 0..=n {
                        for d in p + 1..=n + 1 {
                            let mut visits = old.visits.clone();
                            visits.insert(
                                p,
                                Visit {
                                    job: j,
                                    kind: Handling::Load,
                                },
                            );
                            visits.insert(
                                d,
                                Visit {
                                    job: j,
                                    kind: Handling::Unload,
                                },
                            );
                            let Some(route) = self.evaluate(slot, visits, &busy) else {
                                continue;
                            };
                            let cost = plan.cost - old.cost + route.cost;
                            let rank = (plan.missed, cost);
                            let index = next.partition_point(|x: &Plan| x.rank() <= rank);
                            if index < BEAM_WIDTH {
                                let mut candidate = plan.clone();
                                candidate.routes[s] = route;
                                candidate.cost = cost;
                                next.insert(index, candidate);
                                next.truncate(BEAM_WIDTH);
                            }
                        }
                    }
                }
                plan.missed += 1;
                let index = next.partition_point(|x| x.rank() <= plan.rank());
                if index < BEAM_WIDTH {
                    next.insert(index, plan);
                    next.truncate(BEAM_WIDTH);
                }
            }
            plans = next;
        }
        plans.remove(0).routes
    }
}

fn exceeds(value: f64, capacity: f64) -> bool {
    value > capacity && value - capacity > capacity * f64::EPSILON * 8.0
}

#[derive(Clone)]
struct Plan<'a> {
    routes: Vec<Route<'a>>,
    missed: usize,
    cost: u64,
}
impl Plan<'_> {
    fn rank(&self) -> (usize, u64) {
        (self.missed, self.cost)
    }
}

fn started(b: &Booking, now: Time) -> bool {
    matches!(&b.outcome,Outcome::Scheduled{assignment} if assignment.pickup_at<=now)
}

// An empty truck travelling to another pickup starts a separate trip.
// Repositioning still counts against the driver's shift and route cost.
fn publish(route: Route, orders: &BTreeMap<&str, &Load>, trips: &mut Vec<Trip>) {
    let mut stops = Vec::new();
    let mut loads = BTreeMap::new();
    let mut aboard = 0usize;
    for mut stop in route.stops {
        if stops.is_empty() {
            stop.incoming_leg = None;
        }
        for action in &stop.actions {
            match action.kind {
                Handling::Load => {
                    let load = orders[action.booking_id.as_str()];
                    loads.insert(
                        action.booking_id.clone(),
                        Cargo {
                            cargo: load.cargo.clone(),
                            pallets: load.pallets,
                        },
                    );
                    aboard += 1;
                }
                Handling::Unload => aboard -= 1,
            }
        }
        stops.push(stop);
        if aboard == 0 {
            let id = format!("T-{}", loads.keys().next().unwrap());
            for (i, s) in stops.iter_mut().enumerate() {
                s.id = format!("{id}-{}", i + 1);
            }
            let method = if stops.len() == 2 {
                Method::Conventional
            } else {
                Method::Waypoint
            };
            trips.push(Trip {
                id,
                method,
                loads: std::mem::take(&mut loads),
                stops: std::mem::take(&mut stops),
            });
        }
    }
}

pub fn replan(db: &mut Database, roads: &Roads, now: Time) {
    let mut next: BTreeMap<_, _> = db
        .schedules
        .iter()
        .map(|(id, s)| {
            let active = s
                .trips
                .iter()
                .filter(|t| t.stops[0].arrives_at <= now)
                .cloned()
                .collect();
            (id.clone(), active)
        })
        .collect();
    let problem = Problem::build(db, roads, now, &next);
    let orders = db
        .orders
        .iter()
        .map(|r| (r.booking.id.as_str(), &r.booking.load))
        .collect();
    for (slot, route) in problem.slots.iter().zip(problem.solve()) {
        publish(route, &orders, next.entry(slot.id.to_owned()).or_default());
    }

    let mut pickups = BTreeMap::new();
    let mut assignments = BTreeMap::new();
    for (id, mut trips) in next {
        trips.sort_by_key(|trip| trip.stops[0].arrives_at);
        for trip in &trips {
            for stop in &trip.stops {
                for action in &stop.actions {
                    match action.kind {
                        Handling::Load => {
                            pickups.insert(action.booking_id.clone(), stop.arrives_at);
                        }
                        Handling::Unload => {
                            assignments.insert(
                                action.booking_id.clone(),
                                Assignment {
                                    method: trip.method,
                                    pickup_at: pickups[&action.booking_id],
                                    dropoff_at: stop.arrives_at,
                                },
                            );
                        }
                    }
                }
            }
        }
        let schedule = db.schedules.entry(id).or_default();
        if trips != schedule.trips {
            schedule.trips = trips;
            schedule.revision += 1;
        }
    }
    for record in &mut db.orders {
        let b = &mut record.booking;
        if let Some(assignment) = assignments.remove(&b.id) {
            b.outcome = Outcome::Scheduled { assignment };
        } else if !started(b, now) {
            let reason = if b.load.deliver_by <= now {
                "The delivery deadline has passed."
            } else if db.drivers.values().all(|d| d.availability.is_empty()) {
                "No driver has reported availability."
            } else {
                "No available route fits the truck, warehouse and delivery constraints."
            };
            b.outcome = Outcome::Unassigned {
                reason: reason.into(),
            };
        }
    }
}

#[test]
fn warehouse_checks_simultaneous_occupancy_across_a_shift_change() {
    let start = parse_time("2026-12-12T06:00:00Z").unwrap();
    let site = ("S-01", "WH-01");
    let first = Reservation {
        site,
        start,
        end: start + HANDLING,
        pallets: 2.0,
    };
    let second = Reservation {
        start: first.end,
        end: first.end + HANDLING,
        ..first
    };
    let arrival = start + Duration::minutes(2);
    let busy = [first, second];
    assert_eq!(blocked_until(&busy, site, arrival, 1.0, 3.0), None);
    assert_eq!(
        blocked_until(&busy, site, arrival, 2.0, 3.0),
        Some(first.end)
    );
}
