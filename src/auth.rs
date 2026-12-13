use reqwest::{Client, RequestBuilder, StatusCode, Url, header::HeaderValue, redirect};
use serde::{Deserialize, de::DeserializeOwned};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Account {
    Shipper(String),
    Driver(String),
}

pub enum Auth {
    Demo(BTreeMap<String, Account>),
    Supabase(Supabase),
}

pub enum AuthError {
    Unauthorized,
    Forbidden,
    Unavailable,
}

impl Auth {
    pub fn new(
        accounts: BTreeMap<String, Account>,
        url: Option<&str>,
        key: Option<&str>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        match (url, key) {
            (None, None) if !accounts.is_empty() => Ok(Self::Demo(accounts)),
            (Some(url), Some(key)) if !url.trim().is_empty() && !key.trim().is_empty() => {
                Ok(Self::Supabase(Supabase::new(url.trim(), key.trim())?))
            }
            _ => Err("Set both SUPABASE_URL and SUPABASE_PUBLISHABLE_KEY.".into()),
        }
    }

    pub async fn account(&self, token: &str) -> Result<Account, AuthError> {
        match self {
            Self::Demo(accounts) => accounts.get(token).cloned().ok_or(AuthError::Unauthorized),
            Self::Supabase(supabase) => supabase.account(token).await,
        }
    }

    pub fn project(&self) -> Option<String> {
        match self {
            Self::Demo(_) => None,
            Self::Supabase(supabase) => Some(supabase.user_url.origin().ascii_serialization()),
        }
    }
}

pub struct Supabase {
    client: Client,
    user_url: Url,
    access_url: Url,
    key: HeaderValue,
}

#[derive(Deserialize)]
struct User {
    id: Uuid,
}

#[derive(Deserialize)]
struct Access {
    user_id: Uuid,
    roles: Vec<String>,
    driver_id: Option<String>,
    shipper_id: Option<String>,
}

impl Access {
    fn account(self) -> Result<Account, AuthError> {
        // Match the frontend's toSession. choose_role only sets roles, so a new
        // user owns a private account until an admin assigns an explicit link.
        let owner = |link: Option<String>| {
            link.filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| format!("user:{}", self.user_id))
        };
        for role in self.roles {
            match role.as_str() {
                "driver" => return Ok(Account::Driver(owner(self.driver_id))),
                "shipper" => return Ok(Account::Shipper(owner(self.shipper_id))),
                _ => continue,
            }
        }
        Err(AuthError::Forbidden)
    }
}

impl Supabase {
    fn new(url: &str, key: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let url = Url::parse(url)?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (local && url.scheme() == "http"))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "Use an HTTPS Supabase project URL or a loopback URL for local development.".into(),
            );
        }
        if !key.starts_with("sb_publishable_") {
            return Err("SUPABASE_PUBLISHABLE_KEY must be a publishable key.".into());
        }
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            client,
            user_url: url.join("auth/v1/user")?,
            access_url: url.join("rest/v1/user_access")?,
            key: HeaderValue::from_str(key)?,
        })
    }

    async fn account(&self, token: &str) -> Result<Account, AuthError> {
        // Ask Auth to verify the bearer. Only the returned UUID identifies the user.
        let user: User = self
            .get(self.client.get(self.user_url.clone()), token)
            .await?;
        // Keep RLS active and read the current role even if the JWT hasn't changed.
        let query = self.client.get(self.access_url.clone()).query(&[
            ("select", "user_id,roles,driver_id,shipper_id"),
            ("user_id", &format!("eq.{}", user.id)),
        ]);
        let mut rows: Vec<Access> = self.get(query, token).await?;
        let row = rows.pop().ok_or(AuthError::Forbidden)?;
        if !rows.is_empty() || row.user_id != user.id {
            return Err(AuthError::Unavailable);
        }
        row.account()
    }

    async fn get<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        token: &str,
    ) -> Result<T, AuthError> {
        let response = request
            .header("apikey", &self.key)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| AuthError::Unavailable)?;
        match response.status() {
            StatusCode::OK => response.json().await.map_err(|_| AuthError::Unavailable),
            StatusCode::UNAUTHORIZED => Err(AuthError::Unauthorized),
            StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN if response.url() == &self.user_url => {
                Err(AuthError::Unauthorized)
            }
            StatusCode::FORBIDDEN => Err(AuthError::Forbidden),
            _ => Err(AuthError::Unavailable),
        }
    }
}
