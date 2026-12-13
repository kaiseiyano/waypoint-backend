use crate::{model::*, planner, spatial::Roads};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub owner: String,
    pub booking: Booking,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Database {
    // Older files are demo data. Linked IDs can overlap across auth providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_project: Option<String>,
    pub drivers: BTreeMap<String, Driver>,
    pub warehouses: BTreeMap<String, BTreeMap<String, Warehouse>>,
    pub orders: Vec<Record>,
    pub schedules: BTreeMap<String, Schedule>,
    #[serde(default)]
    pub last_stops: BTreeMap<String, Position>,
}

impl Database {
    fn save(&self, path: &Path) -> io::Result<()> {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(tmp.as_file_mut(), self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    }

    fn expire(&mut self, now: Time) {
        for (id, schedule) in &mut self.schedules {
            let len = schedule.trips.len();
            schedule.trips.retain(|trip| {
                let Some(stop) = trip.stops.last() else {
                    return false;
                };
                if stop.departs_at > now {
                    return true;
                }
                // Keep the end position for repositioning within this shift.
                self.last_stops.insert(
                    id.clone(),
                    Position {
                        lng_lat: stop.place.lng_lat,
                        observed_at: stop.departs_at,
                    },
                );
                false
            });
            if schedule.trips.len() != len {
                schedule.revision += 1;
            }
        }
    }
}

#[derive(Debug)]
pub enum WriteError {
    Invalid(&'static str),
    Storage(io::Error),
}

// One writer builds a complete snapshot off the async runtime. Readers see
// either the old plan or the committed new one, never half a reassignment.
pub struct Store {
    path: PathBuf,
    fixed_time: Option<Time>,
    roads: Roads,
    writer: Mutex<()>,
    snapshots: watch::Sender<Arc<Database>>,
}

impl Store {
    pub fn open(
        path: PathBuf,
        roads: Roads,
        fixed_time: Option<Time>,
        auth_project: Option<String>,
    ) -> io::Result<Arc<Self>> {
        let mut db: Database = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Database {
                auth_project: auth_project.clone(),
                ..Database::default()
            },
            Err(e) => return Err(e),
        };
        if db.auth_project != auth_project {
            return Err(io::Error::other(
                "This data file belongs to a different auth configuration. Use a separate WAYPOINT_DATA path.",
            ));
        }
        let now = fixed_time.unwrap_or_else(Utc::now);
        if !db.orders.is_empty() {
            db.expire(now);
            planner::replan(&mut db, &roads, now);
            db.save(&path)?;
        }
        Ok(Arc::new(Self {
            path,
            roads,
            fixed_time,
            writer: Mutex::new(()),
            snapshots: watch::Sender::new(Arc::new(db)),
        }))
    }

    pub fn now(&self) -> Time {
        self.fixed_time.unwrap_or_else(Utc::now)
    }
    pub fn read(&self) -> Arc<Database> {
        self.snapshots.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<Arc<Database>> {
        self.snapshots.subscribe()
    }

    pub async fn update<T: Send + 'static>(
        self: &Arc<Self>,
        edit: impl FnOnce(&mut Database, Time) -> Result<T, &'static str> + Send + 'static,
    ) -> Result<T, WriteError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = store
                .writer
                .lock()
                .map_err(|_| WriteError::Storage(io::Error::other("writer unavailable")))?;
            let mut next = (*store.read()).clone();
            let now = store.now();
            let result = edit(&mut next, now).map_err(WriteError::Invalid)?;
            next.expire(now);
            planner::replan(&mut next, &store.roads, now);
            next.save(&store.path).map_err(WriteError::Storage)?;
            store.snapshots.send_replace(Arc::new(next));
            Ok(result)
        })
        .await
        .map_err(|e| WriteError::Storage(io::Error::other(e)))?
    }

    pub fn start_expiry(self: &Arc<Self>) {
        if self.fixed_time.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let Some(store) = weak.upgrade() else { break };
                let now = store.now();
                let due = store
                    .read()
                    .schedules
                    .values()
                    .flat_map(|s| &s.trips)
                    .any(|t| t.stops.last().is_some_and(|s| s.departs_at <= now));
                if due && let Err(e) = store.update(|_, _| Ok(())).await {
                    eprintln!("Could not expire completed trips: {e:?}");
                }
            }
        });
    }
}
