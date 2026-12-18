use std::{
   collections::{
      BTreeMap,
      VecDeque,
   },
   fmt::{
      Display,
      Formatter,
      Result as FmtResult,
      Write as _,
   },
   ops::Deref,
   path::{
      Path,
      PathBuf,
   },
   sync::{
      Arc,
      Mutex as StdMutex,
      PoisonError,
      RwLock as StdRwLock,
      atomic::{
         AtomicI64,
         AtomicUsize,
         Ordering,
      },
   },
   time::{
      Duration,
      SystemTime,
      UNIX_EPOCH,
   },
};

use axum::http::{
   HeaderMap,
   HeaderValue,
   StatusCode,
   header,
};
use data_encoding::BASE64;
use ring::hmac;
use serde::{
   Deserialize,
   Serialize,
};
use tokio::{
   fs,
   sync::{
      Mutex,
      Notify,
      OwnedSemaphorePermit,
      RwLock,
      Semaphore,
   },
   time::sleep,
};

use crate::{
   api::{
      endpoints,
      http::{
         HttpClient,
         Proxy,
      },
   },
   error::{
      Error,
      Result,
   },
   types::session::{
      RateLimit,
      Session,
      SessionCredentials,
      SessionKind,
      SessionLimits,
   },
};

#[derive(Serialize)]
pub struct HealthResponse {
   pub sessions:  SessionStats,
   pub requests:  RequestStats,
   pub timestamp: jiff::Timestamp,
}

#[derive(Serialize)]
pub struct SessionStats {
   pub total:     usize,
   pub limited:   usize,
   pub rejected:  usize,
   pub available: usize,
}

#[derive(Serialize)]
pub struct RequestStats {
   pub total:  i32,
   pub by_api: BTreeMap<String, i32>,
}

#[derive(Serialize)]
pub struct DebugResponse {
   pub sessions:  Vec<SessionDetail>,
   pub count:     usize,
   pub timestamp: jiff::Timestamp,
}

#[derive(Serialize)]
pub struct SessionDetail {
   pub id:         i64,
   pub username:   String,
   pub kind:       SessionKind,
   pub limited:    bool,
   pub rejected:   bool,
   pub limited_at: i64,
   pub pending:    i32,
   pub apis:       BTreeMap<String, RateLimit>,
}

/// Pool of authentication sessions for Twitter API.
#[derive(Clone)]
pub struct SessionPool {
   sessions:     Vec<Arc<SessionSlot>>,
   limits:       Arc<RwLock<BTreeMap<i64, SessionLimits>>>,
   cursor:       Arc<AtomicUsize>,
   web_cursor:   Arc<AtomicUsize>,
   state:        Option<Arc<LimitState>>,
   spare_egress: Arc<StdMutex<VecDeque<Arc<Egress>>>>,
}

/// The address a session reaches X from. x.com's edge rate-limits per
/// address, so a refusal pauses every session sharing one.
struct Egress {
   proxy:         Option<Proxy>,
   blocked_until: AtomicI64,
}

impl Egress {
   fn new(proxy: Option<Proxy>) -> Arc<Self> {
      Arc::new(Self {
         proxy,
         blocked_until: AtomicI64::new(0),
      })
   }

   fn blocked(&self) -> bool {
      self.blocked_until.load(Ordering::Relaxed) > jiff::Timestamp::now().as_second()
   }
}

impl Display for Egress {
   fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
      match self.proxy {
         Some(ref proxy) => write!(f, "proxy {proxy}"),
         None => f.write_str("the host"),
      }
   }
}

/// Writes the rate-limit map to disk so a restart does not forget which
/// sessions X has already cut off.
struct LimitState {
   path:    PathBuf,
   dirty:   Notify,
   writing: Mutex<()>,
}

const STATE_FLUSH_INTERVAL: Duration = Duration::from_secs(15);

const EDGE_BACKOFF_SECS: i64 = 30;

const GUEST_SLOTS: usize = 5;

struct SessionSlot {
   credentials:     Arc<SessionCredentials>,
   permits:         Arc<Semaphore>,
   max_concurrency: usize,
   egress:          StdRwLock<Arc<Egress>>,
   guest_token:     Mutex<Option<String>>,
}

impl SessionSlot {
   fn new(
      credentials: SessionCredentials,
      max_concurrency: usize,
      egress: Arc<Egress>,
   ) -> Arc<Self> {
      Arc::new(Self {
         credentials: Arc::new(credentials),
         permits: Arc::new(Semaphore::new(max_concurrency)),
         max_concurrency,
         egress: StdRwLock::new(egress),
         guest_token: Mutex::new(None),
      })
   }

   fn egress(&self) -> Arc<Egress> {
      Arc::clone(&self.egress.read().unwrap_or_else(PoisonError::into_inner))
   }
}

/// A session and the concurrency permit held for its request lifetime.
pub struct SessionLease {
   slot:        Arc<SessionSlot>,
   egress:      Arc<Egress>,
   guest_token: Option<String>,
   _permit:     OwnedSemaphorePermit,
}

impl SessionLease {
   fn new(slot: &Arc<SessionSlot>, permit: OwnedSemaphorePermit) -> Self {
      Self {
         slot:        Arc::clone(slot),
         egress:      slot.egress(),
         guest_token: None,
         _permit:     permit,
      }
   }

   /// The proxy this session's requests leave through, if it has its own.
   pub fn proxy(&self) -> Option<&Proxy> {
      self.egress.proxy.as_ref()
   }

   pub fn guest_token(&self) -> Option<&str> {
      self.guest_token.as_deref()
   }
}

#[derive(Deserialize)]
struct GuestActivation {
   guest_token: String,
}

fn serves(kind: SessionKind, api: &str) -> bool {
   kind != SessionKind::Guest || endpoints::GUEST_OPERATIONS.contains(&api)
}

impl Deref for SessionLease {
   type Target = SessionCredentials;

   fn deref(&self) -> &Self::Target {
      &self.slot.credentials
   }
}

impl SessionPool {
   /// Load sessions from a JSONL file, pinning session `n` to `proxies[n]`
   /// and keeping the rest as spares. With fewer proxies than sessions they
   /// share round-robin, and with none every session leaves from the host.
   #[expect(
      clippy::cognitive_complexity,
      reason = "session loading has inherent branching"
   )]
   pub async fn load(
      path: &Path,
      state_path: Option<PathBuf>,
      max_concurrent_requests: u32,
      proxies: Vec<Proxy>,
   ) -> Result<Self> {
      let parsed = if path.exists() {
         let content = fs::read_to_string(path).await?;
         let mut parsed = Vec::new();

         for line in content.lines() {
            if line.trim().is_empty() {
               continue;
            }
            match serde_json::from_str::<Session>(line) {
               Ok(session) => parsed.push(session),
               Err(err) => {
                  tracing::warn!("Failed to parse session: {err}");
               },
            }
         }

         tracing::info!("Loaded {} sessions", parsed.len());
         parsed
      } else {
         tracing::warn!("Sessions file not found: {}", path.display());
         Vec::new()
      };

      let max_concurrency = usize::try_from(max_concurrent_requests.max(1)).unwrap_or(usize::MAX);
      let slot_count = parsed.len() + GUEST_SLOTS;
      let mut sessions = Vec::with_capacity(slot_count);
      let mut limits = BTreeMap::new();
      let mut egress = if proxies.is_empty() {
         VecDeque::from([Egress::new(None)])
      } else {
         proxies
            .into_iter()
            .map(|proxy| Egress::new(Some(proxy)))
            .collect()
      };
      let assigned = egress
         .drain(..slot_count.min(egress.len()))
         .collect::<Vec<_>>();
      if assigned.iter().any(|pinned| pinned.proxy.is_some()) {
         tracing::info!(
            "Pinned sessions to {} proxies, {} spare",
            assigned.len(),
            egress.len()
         );
      }

      for (index, session) in parsed.into_iter().enumerate() {
         let (creds, lims) = session.into_credentials_and_limits();
         limits.insert(creds.id, lims);
         let pinned = Arc::clone(&assigned[index % assigned.len()]);
         sessions.push(SessionSlot::new(creds, max_concurrency, pinned));
      }

      let state = match state_path {
         Some(state_path) => {
            Self::restore(&state_path, &mut limits).await;
            Some(Arc::new(LimitState {
               path:    state_path,
               dirty:   Notify::new(),
               writing: Mutex::new(()),
            }))
         },
         None => None,
      };

      for number in (1_i64..).take(GUEST_SLOTS) {
         let id = -number;
         let creds = SessionCredentials {
            id,
            username: format!("guest{number}"),
            kind: SessionKind::Guest,
            oauth_token: String::new(),
            oauth_secret: String::new(),
            auth_token: String::new(),
            ct0: String::new(),
         };
         limits.insert(id, SessionLimits::default());
         let pinned = Arc::clone(&assigned[sessions.len() % assigned.len()]);
         sessions.push(SessionSlot::new(creds, max_concurrency, pinned));
      }

      let pool = Self {
         sessions,
         limits: Arc::new(RwLock::new(limits)),
         cursor: Arc::new(AtomicUsize::new(0)),
         web_cursor: Arc::new(AtomicUsize::new(0)),
         state,
         spare_egress: Arc::new(StdMutex::new(egress)),
      };
      pool.spawn_flusher();

      Ok(pool)
   }

   async fn restore(path: &Path, limits: &mut BTreeMap<i64, SessionLimits>) {
      let Ok(content) = fs::read_to_string(path).await else {
         return;
      };
      match serde_json::from_str::<BTreeMap<i64, SessionLimits>>(&content) {
         Ok(saved) => {
            let mut restored = 0_usize;
            for (id, saved_limits) in saved {
               if let Some(slot) = limits.get_mut(&id) {
                  let credentials_hash = slot.credentials_hash;
                  *slot = saved_limits;
                  if slot.credentials_hash != credentials_hash {
                     slot.rejected = false;
                     slot.credentials_hash = credentials_hash;
                  }
                  restored += 1;
               }
            }
            tracing::info!("Restored rate-limit state for {restored} sessions");
         },
         Err(err) => tracing::warn!("Ignoring unreadable session state: {err}"),
      }
   }

   fn spawn_flusher(&self) {
      let Some(state) = self.state.clone() else {
         return;
      };
      let limits = Arc::clone(&self.limits);
      tokio::spawn(async move {
         loop {
            state.dirty.notified().await;
            // Coalesce, since update_session_limit fires on every response.
            sleep(STATE_FLUSH_INTERVAL).await;

            if let Err(err) = Self::store(&state, &limits).await {
               tracing::warn!("Failed to store session state: {err}");
               state.dirty.notify_one();
            }
         }
      });
   }

   async fn store(state: &LimitState, limits: &RwLock<BTreeMap<i64, SessionLimits>>) -> Result<()> {
      let _writing = state.writing.lock().await;
      let snapshot = serde_json::to_string(&*limits.read().await)?;
      let temporary = state.path.with_added_extension("tmp");
      fs::write(&temporary, snapshot).await?;
      fs::rename(&temporary, &state.path).await?;
      Ok(())
   }

   fn mark_dirty(&self) {
      if let Some(state) = self.state.as_ref() {
         state.dirty.notify_one();
      }
   }

   /// Write the state before returning, for the transitions worth a restart.
   async fn persist_now(&self) {
      if let Some(state) = self.state.as_ref()
         && let Err(err) = Self::store(state, &self.limits).await
      {
         tracing::warn!("Failed to store session state: {err}");
         self.mark_dirty();
      }
   }

   /// Acquire an available session for an API request.
   pub(crate) async fn acquire(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
   ) -> Result<SessionLease> {
      self.acquire_excluding(api, required_kind, None).await
   }

   /// Acquire a session while avoiding a token that was just rejected.
   pub(crate) async fn acquire_excluding(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
      excluded_id: Option<i64>,
   ) -> Result<SessionLease> {
      self
         .acquire_with(
            |kind| serves(kind, api).then_some(api),
            required_kind,
            excluded_id,
         )
         .await
   }

   /// Acquire when the endpoint depends on which kind of session is chosen.
   ///
   /// The OAuth and cookie flows call different endpoints for the same feature,
   /// and each keeps its own budget, so picking a session against one key and
   /// then spending the other hides an exhausted bucket from selection.
   pub(crate) async fn acquire_by_kind(
      &self,
      cookie_api: &str,
      oauth_api: &str,
      guest_api: Option<&str>,
   ) -> Result<SessionLease> {
      self
         .acquire_with(
            |kind| {
               match kind {
                  SessionKind::OAuth => Some(oauth_api),
                  SessionKind::Cookie => Some(cookie_api),
                  SessionKind::Guest => guest_api,
               }
            },
            None,
            None,
         )
         .await
   }

   /// Pause the address X's edge refused rather than the account, and move
   /// the session onto a spare proxy if one is left. The paused proxy goes to
   /// the back of the spares, so it has cooled down by the time it returns.
   pub fn back_off_edge(&self, lease: &SessionLease) {
      let now = jiff::Timestamp::now().as_second();
      let previous = lease
         .egress
         .blocked_until
         .swap(now + EDGE_BACKOFF_SECS, Ordering::Relaxed);

      let mut current = lease
         .slot
         .egress
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      if !Arc::ptr_eq(&current, &lease.egress) {
         return;
      }

      let next = {
         let mut spares = self
            .spare_egress
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
         let next = spares.pop_front();
         if next.is_some() {
            spares.push_back(Arc::clone(&lease.egress));
         }
         next
      };
      let Some(spare) = next else {
         drop(current);
         if previous <= now {
            tracing::warn!(
               "upstream edge refused {}, pausing it for {EDGE_BACKOFF_SECS}s",
               lease.egress
            );
         }
         return;
      };

      *current = Arc::clone(&spare);
      drop(current);
      tracing::warn!(
         session_id = lease.id,
         "upstream edge refused {}, moving the session to {spare}",
         lease.egress
      );
   }

   /// Whether some other session still has budget for `api`.
   ///
   /// Filtered the same way acquisition is, `required_kind` included, so a
   /// caller pinned to one kind is not told a replacement exists that
   /// acquisition will then refuse.
   pub(crate) async fn has_unlimited(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
      excluded_id: i64,
   ) -> bool {
      let limits = self.limits.read().await;
      self.sessions.iter().any(|slot| {
         slot.credentials.id != excluded_id
            && required_kind.is_none_or(|kind| slot.credentials.kind == kind)
            && serves(slot.credentials.kind, api)
            && !slot.egress().blocked()
            && limits
               .get(&slot.credentials.id)
               .is_none_or(|session_limits| {
                  !session_limits.rejected && !session_limits.is_limited(api)
               })
      })
   }

   async fn acquire_with<'a>(
      &self,
      api_for: impl Fn(SessionKind) -> Option<&'a str> + Send,
      required_kind: Option<SessionKind>,
      excluded_id: Option<i64>,
   ) -> Result<SessionLease> {
      if self.sessions.is_empty() {
         return Err(Error::NoSessions);
      }

      let limits = self.limits.read().await;
      let start = self.cursor.fetch_add(1, Ordering::Relaxed);
      let (guests, accounts) = (0..self.sessions.len())
         .map(|offset| &self.sessions[(start.wrapping_add(offset)) % self.sessions.len()])
         .filter(|slot| {
            excluded_id != Some(slot.credentials.id)
               && required_kind.is_none_or(|kind| slot.credentials.kind == kind)
               && api_for(slot.credentials.kind).is_some()
               && !limits
                  .get(&slot.credentials.id)
                  .is_some_and(|session_limits| session_limits.rejected)
         })
         .partition::<Vec<_>, _>(|slot| slot.credentials.kind == SessionKind::Guest);

      if accounts.is_empty() && guests.is_empty() {
         return Err(if api_for(SessionKind::Guest).is_none() {
            Error::AccountRequired
         } else {
            Error::NoSessions
         });
      }

      let chosen = {
         let usable = |slot: &Arc<SessionSlot>| {
            !slot.egress().blocked()
               && api_for(slot.credentials.kind).is_some_and(|api| {
                  !limits
                     .get(&slot.credentials.id)
                     .is_some_and(|session_limits| session_limits.is_limited(api))
               })
         };

         let mut queued = None;
         for group in [&accounts, &guests] {
            // Prefer a non-limited session with a permit immediately available.
            for slot in group.iter().filter(|slot| usable(slot)) {
               if let Ok(permit) = Arc::clone(&slot.permits).try_acquire_owned() {
                  return Ok(SessionLease::new(slot, permit));
               }
            }

            // Every usable session is busy, so queue on the next non-limited
            // one.
            queued = group.iter().find(|slot| usable(slot)).copied();
            if queued.is_some() {
               break;
            }
         }
         queued.ok_or(Error::RateLimited)?
      };
      drop(limits);

      let permit = Arc::clone(&chosen.permits)
         .acquire_owned()
         .await
         .map_err(|_| Error::Internal("session request limiter closed".into()))?;
      Ok(SessionLease::new(chosen, permit))
   }

   /// Update rate limit info for a session.
   ///
   /// A successful response with valid rate-limit headers proves the session
   /// is working, so clear the global `limited` flag if it has expired.
   pub async fn update_session_limit(
      &self,
      session_id: i64,
      api: &str,
      limit: i32,
      remaining: i32,
      reset: i64,
   ) {
      let mut limits = self.limits.write().await;

      if let Some(lim) = limits.get_mut(&session_id) {
         lim.rejected = false;
         // The session responded, so clear its expired global limit
         if lim.limited && !lim.is_limited(api) {
            lim.limited = false;
         }
         lim.update_limit(api, limit, remaining, reset);
      }
      drop(limits);

      if remaining <= 0 && reset > jiff::Timestamp::now().as_second() {
         self.persist_now().await;
      } else {
         self.mark_dirty();
      }
   }

   /// Mark one API as rate limited for a session, leaving its other endpoints
   /// usable. Each endpoint has its own budget, so a 429 on one says nothing
   /// about the rest.
   pub async fn mark_endpoint_limited(&self, session_id: i64, api: &str) {
      let mut limits = self.limits.write().await;

      if let Some(lim) = limits.get_mut(&session_id) {
         lim.limit_endpoint(api);
      }
      drop(limits);
      self.persist_now().await;
   }

   /// Mark a session's credentials as refused, taking it out of rotation until
   /// the tokens are replaced.
   pub async fn mark_rejected(&self, lease: &SessionLease) {
      if lease.kind == SessionKind::Guest {
         let mut token = lease.slot.guest_token.lock().await;
         if *token == lease.guest_token {
            *token = None;
         }
         drop(token);
         return;
      }

      let mut limits = self.limits.write().await;

      if let Some(lim) = limits.get_mut(&lease.id) {
         lim.rejected = true;
      }
      drop(limits);
      self.persist_now().await;
   }

   /// Give a guest lease its slot's token, activating a fresh one when the
   /// slot has none. A no-op for account sessions.
   pub(crate) async fn activate_guest(
      &self,
      lease: &mut SessionLease,
      http: &HttpClient,
   ) -> Result<()> {
      if lease.kind != SessionKind::Guest {
         return Ok(());
      }

      let mut token = lease.slot.guest_token.lock().await;
      if token.is_none() {
         let mut headers = HeaderMap::new();
         headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static(endpoints::BEARER_TOKEN),
         );
         let response = http
            .post_via(lease.proxy(), endpoints::GUEST_ACTIVATE_URL, &headers)
            .await?;

         if response.status() == StatusCode::TOO_MANY_REQUESTS {
            self.back_off_edge(lease);
            return Err(Error::RateLimited);
         }
         if !response.status().is_success() {
            return Err(Error::TwitterApi(format!(
               "guest activation failed: {}",
               response.status()
            )));
         }

         let activation = response.json::<GuestActivation>().await?;
         self
            .limits
            .write()
            .await
            .insert(lease.id, SessionLimits::default());
         tracing::info!(session_id = lease.id, "activated a guest token");
         *token = Some(activation.guest_token);
      }

      lease.guest_token.clone_from(&token);
      drop(token);
      Ok(())
   }

   /// Mark a session as globally rate limited.
   pub async fn mark_limited(&self, session_id: i64) {
      let mut limits = self.limits.write().await;

      if let Some(lim) = limits.get_mut(&session_id) {
         lim.limited = true;
         lim.limited_at = jiff::Timestamp::now().as_second();
      }
      drop(limits);
      self.persist_now().await;
   }

   /// Get session count.
   pub const fn len(&self) -> usize {
      self.sessions.len()
   }

   /// Check if pool is empty.
   pub const fn is_empty(&self) -> bool {
      self.sessions.is_empty()
   }

   /// Cookie header and proxy of the next healthy cookie session, for requests
   /// that fetch x.com's web app rather than the API. Takes no concurrency
   /// permit, since those pages are outside the per-session API rate limits.
   pub(crate) async fn web_session(&self) -> Option<(String, Option<Proxy>)> {
      let limits = self.limits.read().await;
      let is_cookie = |slot: &&Arc<SessionSlot>| {
         let creds = &slot.credentials;
         creds.kind == SessionKind::Cookie && !creds.auth_token.is_empty() && !creds.ct0.is_empty()
      };

      let healthy = self
         .sessions
         .iter()
         .filter(is_cookie)
         .filter(|slot| {
            !limits
               .get(&slot.credentials.id)
               .is_some_and(|lim| lim.rejected)
         })
         .collect::<Vec<_>>();
      let usable = if healthy.is_empty() {
         self.sessions.iter().filter(is_cookie).collect::<Vec<_>>()
      } else {
         healthy
      };

      let slot =
         usable.get(self.web_cursor.fetch_add(1, Ordering::Relaxed) % usable.len().max(1))?;
      let creds = &slot.credentials;

      Some((
         format!("auth_token={}; ct0={}", creds.auth_token, creds.ct0),
         slot.egress().proxy.clone(),
      ))
   }

   /// Get health statistics about the session pool.
   pub async fn get_health(&self) -> HealthResponse {
      let limits = self.limits.read().await;

      let mut limited_count = 0;
      let mut rejected_count = 0;
      let mut total_requests = 0;
      let mut by_api = BTreeMap::<String, i32>::new();

      for lim in limits.values() {
         // Counted once by effective state, since a session can carry both
         // flags and a global limit expires on its own.
         if lim.rejected {
            rejected_count += 1;
         } else if lim.is_globally_limited() {
            limited_count += 1;
         }

         for (api, limit_info) in &lim.apis {
            let used = limit_info.limit - limit_info.remaining;
            total_requests += used;
            *by_api.entry(api.clone()).or_default() += used;
         }
      }
      drop(limits);

      HealthResponse {
         sessions:  SessionStats {
            total:     self.sessions.len(),
            limited:   limited_count,
            rejected:  rejected_count,
            // Endpoint budgets are per API, so this counts only sessions that
            // are unusable for every endpoint.
            available: self
               .sessions
               .len()
               .saturating_sub(limited_count + rejected_count),
         },
         requests:  RequestStats {
            total: total_requests,
            by_api,
         },
         timestamp: jiff::Timestamp::now(),
      }
   }

   /// Get detailed debug info about sessions.
   pub async fn get_debug(&self) -> DebugResponse {
      let limits = self.limits.read().await;

      let sessions = self
         .sessions
         .iter()
         .map(|slot| {
            let sess = &slot.credentials;
            let lim = limits.get(&sess.id);
            SessionDetail {
               id:         sess.id,
               username:   sess.username.clone(),
               kind:       sess.kind,
               limited:    lim.is_some_and(|sl| sl.limited),
               rejected:   lim.is_some_and(|sl| sl.rejected),
               limited_at: lim.map_or(0, |sl| sl.limited_at),
               pending:    i32::try_from(
                  slot
                     .max_concurrency
                     .saturating_sub(slot.permits.available_permits()),
               )
               .unwrap_or(i32::MAX),
               apis:       lim.map_or_default(|sl| sl.apis.clone()),
            }
         })
         .collect();

      DebugResponse {
         sessions,
         count: self.sessions.len(),
         timestamp: jiff::Timestamp::now(),
      }
   }
}

/// Sign a request with `OAuth1`.
pub fn oauth1_sign(
   method: &str,
   url: &str,
   params: &[(&str, &str)],
   oauth_token: &str,
   oauth_secret: &str,
) -> String {
   let timestamp = jiff::Timestamp::now().as_second().to_string();
   let nonce = format!(
      "{:032x}",
      SystemTime::now()
         .duration_since(UNIX_EPOCH)
         .unwrap()
         .as_nanos()
   );

   let mut oauth_params = vec![
      ("oauth_consumer_key", super::endpoints::CONSUMER_KEY),
      ("oauth_nonce", &nonce),
      ("oauth_signature_method", "HMAC-SHA1"),
      ("oauth_timestamp", &timestamp),
      ("oauth_token", oauth_token),
      ("oauth_version", "1.0"),
   ];

   // RFC 5849 requires sorting by percent-encoded key and then encoded value.
   let mut all_params = params.to_vec();
   all_params.extend(oauth_params.iter().copied());
   let param_string = normalized_parameter_string(&all_params);

   let base_string = format!(
      "{}&{}&{}",
      method.to_uppercase(),
      percent_encode(url),
      percent_encode(&param_string)
   );

   let signing_key = format!(
      "{}&{}",
      percent_encode(super::endpoints::CONSUMER_SECRET),
      percent_encode(oauth_secret)
   );

   let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, signing_key.as_bytes());
   let tag = hmac::sign(&key, base_string.as_bytes());
   let signature = BASE64.encode(tag.as_ref());

   oauth_params.push(("oauth_signature", &signature));

   let auth_header = oauth_params
      .iter()
      .map(|&(param, val)| format!("{}=\"{}\"", param, percent_encode(val)))
      .collect::<Vec<_>>()
      .join(", ");

   format!("OAuth {auth_header}")
}

fn percent_encode(input: &str) -> String {
   let mut encoded = String::with_capacity(input.len());
   for byte in input.as_bytes() {
      if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
         encoded.push(char::from(*byte));
      } else {
         let _ = write!(encoded, "%{byte:02X}");
      }
   }
   encoded
}

fn normalized_parameter_string(params: &[(&str, &str)]) -> String {
   let mut encoded = params
      .iter()
      .map(|&(key, value)| (percent_encode(key), percent_encode(value)))
      .collect::<Vec<_>>();
   encoded.sort();
   encoded
      .into_iter()
      .map(|(key, value)| format!("{key}={value}"))
      .collect::<Vec<_>>()
      .join("&")
}

#[cfg(test)]
mod tests {
   use std::{
      env,
      process,
      time::Duration,
   };

   use tokio::{
      fs,
      time::timeout,
   };

   use super::{
      SessionKind,
      SessionPool,
      normalized_parameter_string,
      percent_encode,
   };

   #[test]
   fn oauth_percent_encoding_follows_rfc_5849() {
      assert_eq!(
         percent_encode("Ladies + Gentlemen"),
         "Ladies%20%2B%20Gentlemen"
      );
      assert_eq!(percent_encode("-._~"), "-._~");
      assert_eq!(percent_encode("☃"), "%E2%98%83");
   }

   #[test]
   fn oauth_parameters_sort_by_encoded_key_and_value() {
      let params = [
         ("b5", "="),
         ("a3", "a"),
         ("c@", ""),
         ("a2", "r b"),
         ("c2", ""),
         ("a3", "2 q"),
      ];
      assert_eq!(
         normalized_parameter_string(&params),
         "a2=r%20b&a3=2%20q&a3=a&b5=%3D&c%40=&c2="
      );
   }

   #[tokio::test]
   async fn pool_filters_kinds_rotates_and_enforces_concurrency() {
      let path = env::temp_dir().join(format!("teapot-session-pool-{}.jsonl", process::id()));
      let sessions = concat!(
         r#"{"id":1,"username":"cookie","kind":"cookie","auth_token":"a","ct0":"c"}"#,
         "\n",
         r#"{"id":2,"username":"oauth-one","kind":"oauth","oauth_token":"a","oauth_secret":"s"}"#,
         "\n",
         r#"{"id":3,"username":"oauth-two","kind":"oauth","oauth_token":"b","oauth_secret":"t"}"#,
         "\n"
      );
      fs::write(&path, sessions).await.unwrap();
      let pool = SessionPool::load(&path, None, 1, Vec::new()).await.unwrap();

      let cookie = pool
         .acquire("cookie-api", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(cookie.id, 1);
      assert!(
         timeout(
            Duration::from_millis(10),
            pool.acquire("cookie-api", Some(SessionKind::Cookie)),
         )
         .await
         .is_err()
      );
      drop(cookie);

      let first = pool
         .acquire("oauth-api", Some(SessionKind::OAuth))
         .await
         .unwrap();
      let first_id = first.id;
      drop(first);
      let second = pool
         .acquire("oauth-api", Some(SessionKind::OAuth))
         .await
         .unwrap();
      assert_ne!(first_id, second.id);

      fs::remove_file(path).await.unwrap();
   }
}
