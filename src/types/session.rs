#![expect(
   clippy::module_name_repetitions,
   reason = "the module is the namespace and the prefix names the domain"
)]
use std::{
   collections::BTreeMap,
   hash::{
      DefaultHasher,
      Hash as _,
      Hasher as _,
   },
};

use serde::{
   Deserialize,
   Serialize,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimit {
   pub limit:     i32,
   pub remaining: i32,
   pub reset:     i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
   #[default]
   OAuth,
   Cookie,
   #[serde(skip_deserializing)]
   Guest,
}

/// Immutable session credentials, loaded once and `Arc`-shared.
#[derive(Debug, Clone, Serialize)]
pub struct SessionCredentials {
   pub id:           i64,
   pub username:     String,
   pub kind:         SessionKind,
   pub oauth_token:  String,
   pub oauth_secret: String,
   pub auth_token:   String,
   pub ct0:          String,
}

/// Mutable rate-limit state, stored separately in the pool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionLimits {
   pub limited:          bool,
   pub limited_at:       i64,
   /// The credentials themselves were refused, which no amount of waiting
   /// fixes, so this is kept apart from the rate-limit state that expires.
   pub rejected:         bool,
   pub credentials_hash: u64,
   pub apis:             BTreeMap<String, RateLimit>,
}

/// How long a globally-limited session stays limited before auto-recovery (15
/// min).
const GLOBAL_LIMIT_DURATION_SECS: i64 = 15 * 60;

impl SessionLimits {
   /// Check if rate limited for a specific API.
   pub fn is_limited(&self, api: &str) -> bool {
      if self.is_globally_limited() {
         return true;
      }
      if let Some(limit) = self.apis.get(api) {
         let now = jiff::Timestamp::now().as_second();
         if limit.remaining == 0 && limit.reset > now {
            return true;
         }
      }
      false
   }

   /// Whether the session-wide limit is set and has not yet expired.
   #[must_use]
   pub fn is_globally_limited(&self) -> bool {
      // Cleared on the next mutable access rather than here.
      self.limited
         && jiff::Timestamp::now().as_second() - self.limited_at < GLOBAL_LIMIT_DURATION_SECS
   }

   pub fn update_limit(&mut self, api: &str, limit: i32, remaining: i32, reset: i64) {
      self.apis.insert(api.to_owned(), RateLimit {
         limit,
         remaining,
         reset,
      });
   }

   /// Record a single API as exhausted for the rest of the window.
   ///
   /// For a 429 that arrives without `x-rate-limit-*` headers, where nothing
   /// would otherwise be recorded and the session would retry immediately.
   pub fn limit_endpoint(&mut self, api: &str) {
      let now = jiff::Timestamp::now().as_second();
      let limit = self.apis.get(api).map_or(0, |rate| rate.limit);
      self.update_limit(api, limit, 0, now + GLOBAL_LIMIT_DURATION_SECS);
   }
}

/// Authentication session for Twitter API (used for JSONL deserialization).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
   pub id:         i64,
   pub username:   String,
   pub pending:    i32,
   pub limited:    bool,
   pub limited_at: i64,
   pub apis:       BTreeMap<String, RateLimit>,
   pub kind:       SessionKind,

   pub oauth_token:  String,
   pub oauth_secret: String,

   pub auth_token: String,
   pub ct0:        String,
}

impl Session {
   /// Split into immutable credentials and mutable rate-limit state.
   pub fn into_credentials_and_limits(self) -> (SessionCredentials, SessionLimits) {
      let mut hasher = DefaultHasher::new();
      (
         &self.oauth_token,
         &self.oauth_secret,
         &self.auth_token,
         &self.ct0,
      )
         .hash(&mut hasher);

      (
         SessionCredentials {
            id:           self.id,
            username:     self.username,
            kind:         self.kind,
            oauth_token:  self.oauth_token,
            oauth_secret: self.oauth_secret,
            auth_token:   self.auth_token,
            ct0:          self.ct0,
         },
         SessionLimits {
            limited:          self.limited,
            limited_at:       self.limited_at,
            rejected:         false,
            credentials_hash: hasher.finish(),
            apis:             self.apis,
         },
      )
   }
}
