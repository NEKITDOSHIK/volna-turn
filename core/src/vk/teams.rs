// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Account-free VK Calls access through the VK Teams guest flow.
//!
//! No personal VK account, OAuth token or cookies are used. A guest identity
//! is obtained from VK Teams anonymously:
//!
//! 1. `rapi/auth/guest` (scopes `calls/probe`) -> guest token + `sn`;
//! 2. `wim/aim/startSession` -> `aimsid`;
//! 3. `rapi/okcalls/getAuthToken` -> OK Calls token;
//! 4. `auth.anonymLogin` with the VK Teams application key -> `session_key`;
//! 5. `vchat.startConversation` (owner) or `vchat.joinConversationByLink`
//!    (guest) -> signaling endpoint + TURN credentials (+ join link).
//!
//! The guest identity, session and local rate-limit state are kept in an
//! AES-256-GCM sealed cache under the chat data directory. Conversation
//! creation is protected by local circuit breakers (40 attempts per 10
//! minutes, at least 2 seconds between attempts). An attempt whose outcome is
//! unknown (timeout, network error, malformed response) is never replayed
//! automatically: a fresh explicit attempt is allowed only after a minute.

use super::calls::{CallJoin, parse_bundle, scalar_string};
use crate::rooms::crypto::{open_aes, random_bytes, random_hex, seal_aes};
use crate::rooms::room::unix_ms;
use crate::rooms::store::base_dir;
use anyhow::{Context, Result as AnyResult};
use primp::header::{self, HeaderMap, HeaderValue};
use primp::{Client, Impersonate, ImpersonateOS};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::form_urlencoded;

const TEAMS_API: &str = "https://u.myteam.vmailru.net/api/v149/";
const TEAMS_CALLS_API: &str = "https://calls.okcdn.ru/fb.do";
const TEAMS_APP_KEY: &str = "CIAPPDKGDIHBABABA";
const TEAMS_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 13) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const CACHE_VERSION: u32 = 1;
const CACHE_FILE: &str = ".vk_teams_cache.enc";
const KEY_FILE: &str = ".vk_teams_key.bin";
const CACHE_AAD: &[u8] = b"volna:vk-teams-cache:v1";

/// Local circuit breaker: at most this many reservation attempts per window.
const ATTEMPT_WINDOW_MS: u64 = 10 * 60 * 1000;
const MAX_ATTEMPTS: usize = 40;
/// Minimum delay between two conversation-creation reservations.
const MIN_ATTEMPT_GAP_MS: u64 = 2000;
/// An attempt with an unknown outcome blocks replay for this long.
const PENDING_GRACE_MS: u64 = 60_000;
/// Reuse the anonymous guest identity for at most a day.
const GUEST_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const DEFAULT_RETRY_AFTER_MS: u64 = 60_000;
const STORAGE_ERROR: &str = "не удалось сохранить гостевой доступ VK Teams на устройстве";

#[derive(Debug, Clone)]
pub struct TeamsFailure {
    pub stage: &'static str,
    pub code: String,
    pub wait_ms: Option<u64>,
    /// `true` when the provider explicitly answered (an API error or a
    /// complete but unusable response), so no uncertain write is pending.
    pub api_rejected: bool,
    pub detail: Option<String>,
}

impl TeamsFailure {
    fn new(stage: &'static str, code: impl Into<String>) -> Self {
        Self {
            stage,
            code: code.into(),
            wait_ms: None,
            api_rejected: false,
            detail: None,
        }
    }

    fn api(stage: &'static str, code: impl Into<String>, detail: Option<String>) -> Self {
        let mut failure = Self::new(stage, code);
        failure.api_rejected = true;
        failure.detail = detail;
        failure
    }

    /// Retry classification: only acknowledged temporary refusals may be
    /// retried, while unknown outcomes of guest or conversation creation
    /// never are.
    pub fn can_retry(&self) -> bool {
        let code = self.code.as_str();
        if code == "LIMIT" || code == "HTTP_429" {
            return true;
        }
        if (self.stage == "call" || self.stage == "login")
            && matches!(code, "API_2" | "API_8" | "API_11")
        {
            return true;
        }
        if matches!(self.stage, "guest" | "call" | "turn") {
            return false;
        }
        if self.stage == "session" && matches!(code, "API_408" | "API_430" | "API_607") {
            return true;
        }
        code == "NETWORK"
            || code == "RESPONSE"
            || code == "HTTP_408"
            || code.starts_with("HTTP_5")
    }

    pub fn user_message(&self) -> String {
        let code = self.code.as_str();
        match code {
            "RETRY_REQUIRED" => format!(
                "VK Teams не подтвердил предыдущую попытку. Повторите через {}.",
                wait_text(self.wait_ms.unwrap_or(PENDING_GRACE_MS))
            ),
            "LIMIT" | "HTTP_429" => format!(
                "VK Teams временно ограничил запросы. Повторите через {}.",
                wait_text(self.wait_ms.unwrap_or(DEFAULT_RETRY_AFTER_MS))
            ),
            "STORAGE" => "Не удалось сохранить гостевой доступ VK Teams на устройстве.".to_owned(),
            "API_1114" => {
                "Ссылка на звонок не подходит для входа через VK Teams. Проверьте ссылку."
                    .to_owned()
            }
            "API_102" => "Сессия VK Teams устарела. Повторите попытку.".to_owned(),
            "API_2" | "API_8" | "API_11" => {
                "VK Teams временно недоступен. Повторите попытку позже.".to_owned()
            }
            "NETWORK" | "HTTP_408" => {
                "Нет связи с VK Teams. Проверьте интернет и повторите попытку.".to_owned()
            }
            code if code.starts_with("HTTP_5") => {
                "Сервер VK Teams временно недоступен. Повторите попытку позже.".to_owned()
            }
            "RESPONSE" => "VK Teams вернул неожиданный ответ. Повторите попытку.".to_owned(),
            _ => {
                let base = format!(
                    "VK Teams отклонил запрос (этап «{}», код {}).",
                    stage_label(self.stage),
                    self.code
                );
                match &self.detail {
                    Some(detail) if !detail.is_empty() => format!("{base} {detail}"),
                    _ => base,
                }
            }
        }
    }
}

impl std::fmt::Display for TeamsFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for TeamsFailure {}

fn stage_label(stage: &str) -> &str {
    match stage {
        "guest" => "гостевой доступ",
        "session" => "сессия Teams",
        "token" => "токен звонков",
        "login" => "вход в звонки",
        "call" => "создание звонка",
        "turn" => "параметры звонка",
        _ => stage,
    }
}

fn wait_text(wait_ms: u64) -> String {
    let seconds = wait_ms.div_ceil(1000).max(1);
    if seconds >= 60 {
        format!("{} мин", seconds.div_ceil(60))
    } else {
        format!("{seconds} с")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TeamsGuest {
    device_id: String,
    guest_token: String,
    user_sn: String,
    aimsid: String,
    call_token: String,
    session_key: String,
    pending: String,
    run_id: String,
    at_ms: u64,
    created_at_ms: u64,
}

impl TeamsGuest {
    fn fresh(now_ms: u64) -> Self {
        Self {
            device_id: uuid::Uuid::new_v4().to_string(),
            guest_token: String::new(),
            user_sn: String::new(),
            aimsid: String::new(),
            call_token: String::new(),
            session_key: String::new(),
            pending: String::new(),
            run_id: String::new(),
            at_ms: 0,
            created_at_ms: now_ms,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TeamsCache {
    version: u32,
    guest: Option<TeamsGuest>,
    attempts_ms: Vec<u64>,
    #[serde(default)]
    pause_until_ms: u64,
    #[serde(default)]
    pause_stage: String,
    #[serde(default)]
    pause_code: String,
}

impl Default for TeamsCache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            guest: None,
            attempts_ms: Vec::new(),
            pause_until_ms: 0,
            pause_stage: String::new(),
            pause_code: String::new(),
        }
    }
}

fn flow_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// VK Teams guest client: creates a VK call without a VK account (owner) or
/// joins an existing call by its join-link hash (guest).
pub struct TeamsApi {
    client: Client,
    dir: PathBuf,
    run_id: String,
}

impl TeamsApi {
    pub fn new() -> AnyResult<Self> {
        Self::with_dir(base_dir())
    }

    pub fn with_dir(dir: PathBuf) -> AnyResult<Self> {
        let client = Client::builder()
            .impersonate(Impersonate::Chrome)
            .impersonate_os(ImpersonateOS::Windows)
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(8))
            .redirect(primp::redirect::Policy::none())
            .dns_resolver(crate::net::dns::global())
            .build()
            .context("не удалось создать HTTP-клиент для VK Teams")?;
        Ok(Self {
            client,
            dir,
            run_id: uuid::Uuid::new_v4().to_string(),
        })
    }

    /// Owner: create a new VK call through a VK Teams guest identity.
    pub async fn create_call(&self) -> std::result::Result<CallJoin, TeamsFailure> {
        let _guard = flow_lock().lock().await;
        let mut cache = self.load_cache();
        self.prepare_guest(&mut cache).await?;
        self.start_call(&mut cache, None).await
    }

    /// Guest: join an existing VK call by its join-link hash.
    pub async fn join_call(&self, join_hash: &str) -> std::result::Result<CallJoin, TeamsFailure> {
        let hash = normalize_join_hash(join_hash)?;
        let _guard = flow_lock().lock().await;
        let mut cache = self.load_cache();
        self.prepare_guest(&mut cache).await?;
        self.start_call(&mut cache, Some(&hash)).await
    }

    // -----------------------------------------------------------------------
    // Cache
    // -----------------------------------------------------------------------

    fn read_key(&self) -> Option<[u8; 32]> {
        let bytes = std::fs::read(self.dir.join(KEY_FILE)).ok()?;
        let key: [u8; 32] = bytes.try_into().ok()?;
        Some(key)
    }

    fn load_cache(&self) -> TeamsCache {
        let Some(key) = self.read_key() else {
            return TeamsCache::default();
        };
        let Ok(bytes) = std::fs::read(self.dir.join(CACHE_FILE)) else {
            return TeamsCache::default();
        };
        if bytes.len() > 256 * 1024 {
            return TeamsCache::default();
        }
        let Ok(plain) = open_aes(&key, CACHE_AAD, &bytes) else {
            return TeamsCache::default();
        };
        match serde_json::from_slice::<TeamsCache>(&plain) {
            Ok(cache)
                if cache.version == CACHE_VERSION
                    && cache.attempts_ms.len() <= 256
                    && cache.guest.as_ref().is_none_or(|guest| guest.pending.len() <= 16) =>
            {
                cache
            }
            _ => TeamsCache::default(),
        }
    }

    fn save_cache(&self, cache: &TeamsCache) -> Result<(), TeamsFailure> {
        let storage = || TeamsFailure::new("storage", "STORAGE");
        let key = match self.read_key() {
            Some(key) => key,
            None => {
                let key: [u8; 32] = random_bytes();
                std::fs::create_dir_all(&self.dir).map_err(|_| storage())?;
                atomic_write(&self.dir.join(KEY_FILE), &key).map_err(|_| storage())?;
                key
            }
        };
        let plain = serde_json::to_vec(cache).map_err(|_| storage())?;
        let sealed = seal_aes(&key, CACHE_AAD, &plain).map_err(|_| storage())?;
        std::fs::create_dir_all(&self.dir).map_err(|_| storage())?;
        atomic_write(&self.dir.join(CACHE_FILE), &sealed).map_err(|_| storage())?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Guest identity and OK session
    // -----------------------------------------------------------------------

    async fn prepare_guest(&self, cache: &mut TeamsCache) -> Result<(), TeamsFailure> {
        check_pending(cache, unix_ms())?;
        let now = unix_ms();
        // An identity older than a day is simply replaced with a fresh guest.
        if cache
            .guest
            .as_ref()
            .is_some_and(|guest| now.saturating_sub(guest.created_at_ms) >= GUEST_TTL_MS)
        {
            cache.guest = None;
        }
        if let Some(failure) = pause_failure(cache, now, "guest") {
            return Err(failure);
        }
        self.save_cache(cache)?;

        // 1. Anonymous VK Teams guest token.
        let need_guest = cache
            .guest
            .as_ref()
            .is_none_or(|guest| guest.guest_token.is_empty() || guest.user_sn.is_empty());
        if need_guest {
            self.reserve(cache, "guest").await?;
            let body = serde_json::json!({
                "reqId": uuid::Uuid::new_v4().to_string(),
                "params": { "name": "Guest", "scopes": ["calls/probe"] },
            });
            let result = self
                .post_json("guest", &format!("{TEAMS_API}rapi/auth/guest"), &body, None)
                .await;
            let value = match result {
                Ok(value) => value,
                Err(failure) => return Err(self.fail_guest(cache, failure)),
            };
            let token = value
                .pointer("/results/token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let sn = value
                .pointer("/results/sn")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if token.is_empty() || sn.is_empty() {
                // A success envelope without the expected fields is treated
                // as an unknown outcome: the guest may exist on the server.
                let failure = self.settle_failure(cache, TeamsFailure::new("guest", "RESPONSE"), false);
                return Err(failure);
            }
            let guest = cache.guest.get_or_insert_with(|| TeamsGuest::fresh(unix_ms()));
            guest.guest_token = token;
            guest.user_sn = sn;
            guest.pending.clear();
            guest.run_id.clear();
            self.save_cache(cache)?;
        }

        // 2. AIM session for the Teams guest.
        if cache.guest.as_ref().is_some_and(|guest| guest.aimsid.is_empty()) {
            let (token, sn, device) = {
                let guest = cache.guest.as_ref().expect("guest");
                (
                    guest.guest_token.clone(),
                    guest.user_sn.clone(),
                    guest.device_id.clone(),
                )
            };
            let ts = (unix_ms() / 1000).to_string();
            let fields = [
                ("ts", ts.as_str()),
                ("a", token.as_str()),
                ("userSn", sn.as_str()),
                ("k", "ic1zmlWFTdkiTnkL"),
                ("view", "online"),
                ("clientName", "webVKTeams"),
                ("language", "en-US"),
                ("deviceId", device.as_str()),
                ("sessionTimeout", "2592000"),
                (
                    "assertCaps",
                    "094613584C7F11D18222444553540000,0946135C4C7F11D18222444553540000",
                ),
                ("events", "myInfo,presence,webrtcMsg"),
            ];
            let result = self
                .post_form(
                    "session",
                    &format!("{TEAMS_API}wim/aim/startSession"),
                    &fields,
                )
                .await;
            let value = match result {
                Ok(value) => value,
                Err(failure) => return Err(self.settle_failure(cache, failure, false)),
            };
            let aimsid = value
                .pointer("/response/data/aimsid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if aimsid.is_empty() {
                let failure = TeamsFailure::api("session", "RESPONSE", None);
                return Err(self.settle_failure(cache, failure, false));
            }
            cache.guest.as_mut().expect("guest").aimsid = aimsid;
            self.save_cache(cache)?;
        }

        // 3. OK Calls auth token bound to the AIM session.
        if cache.guest.as_ref().is_some_and(|guest| guest.call_token.is_empty()) {
            let aimsid = cache.guest.as_ref().expect("guest").aimsid.clone();
            let body = serde_json::json!({
                "reqId": uuid::Uuid::new_v4().to_string(),
                "aimsid": aimsid,
            });
            let result = self
                .post_json(
                    "token",
                    &format!("{TEAMS_API}rapi/okcalls/getAuthToken"),
                    &body,
                    Some(&aimsid),
                )
                .await;
            let value = match result {
                Ok(value) => value,
                Err(failure) => return Err(self.settle_failure(cache, failure, false)),
            };
            let call_token = value
                .pointer("/results/token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if call_token.is_empty() {
                let failure = TeamsFailure::api("token", "RESPONSE", None);
                return Err(self.settle_failure(cache, failure, false));
            }
            cache.guest.as_mut().expect("guest").call_token = call_token;
            self.save_cache(cache)?;
        }

        // 4. Anonymous OK Calls session.
        if cache.guest.as_ref().is_some_and(|guest| guest.session_key.is_empty()) {
            self.login_session(cache).await?;
        }
        Ok(())
    }

    async fn login_session(&self, cache: &mut TeamsCache) -> Result<(), TeamsFailure> {
        let (device_id, call_token) = {
            let Some(guest) = cache.guest.as_ref() else {
                return Err(TeamsFailure::new("login", "RESPONSE"));
            };
            (guest.device_id.clone(), guest.call_token.clone())
        };
        let session_data = serde_json::json!({
            "version": 3,
            "device_id": device_id,
            "client_version": "1.1",
            "client_type": "SDK_JS",
            "auth_token": call_token,
        })
        .to_string();
        let fields = [
            ("method", "auth.anonymLogin"),
            ("application_key", TEAMS_APP_KEY),
            ("format", "JSON"),
            ("session_data", session_data.as_str()),
        ];
        let result = self.post_form("login", TEAMS_CALLS_API, &fields).await;
        let value = match result {
            Ok(value) => value,
            Err(failure) => return Err(self.settle_failure(cache, failure, false)),
        };
        let session_key = value
            .get("session_key")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let Some(session_key) = session_key else {
            let failure = TeamsFailure::api("login", "RESPONSE", None);
            return Err(self.settle_failure(cache, failure, false));
        };
        cache.guest.as_mut().expect("guest").session_key = session_key;
        self.save_cache(cache)?;
        Ok(())
    }

    fn fail_guest(&self, cache: &mut TeamsCache, failure: TeamsFailure) -> TeamsFailure {
        let acknowledged = failure.api_rejected || failure.can_retry();
        self.settle_failure(cache, failure, acknowledged)
    }

    /// Apply local pause state (when the provider asked to wait) and, for
    /// acknowledged failures, clear the pending marker.
    fn settle_failure(
        &self,
        cache: &mut TeamsCache,
        mut failure: TeamsFailure,
        clear_pending: bool,
    ) -> TeamsFailure {
        if clear_pending
            && let Some(guest) = cache.guest.as_mut()
        {
            guest.pending.clear();
            guest.run_id.clear();
        }
        let now = unix_ms();
        if let Some(wait) = failure.wait_ms {
            let wait = wait.max(1000);
            cache.pause_until_ms = now.saturating_add(wait);
            cache.pause_stage = failure.stage.to_owned();
            cache.pause_code = failure.code.clone();
            failure.wait_ms = Some(wait);
        }
        let _ = self.save_cache(cache);
        failure
    }

    // -----------------------------------------------------------------------
    // Conversation creation
    // -----------------------------------------------------------------------

    async fn start_call(
        &self,
        cache: &mut TeamsCache,
        join_hash: Option<&str>,
    ) -> Result<CallJoin, TeamsFailure> {
        self.reserve(cache, "call").await?;
        match self.dispatch_call(cache, join_hash).await {
            Ok(bundle) => {
                if let Some(guest) = cache.guest.as_mut() {
                    guest.pending.clear();
                    guest.run_id.clear();
                }
                self.save_cache(cache)?;
                Ok(bundle)
            }
            Err(failure) if failure.stage == "call" && failure.code == "API_102" => {
                // OK documents 102 as an expired session key. The call was
                // rejected, so renew the key once with the same guest.
                if let Some(guest) = cache.guest.as_mut() {
                    guest.session_key.clear();
                }
                let _ = self.save_cache(cache);
                crate::log_error!(
                    "[chat] сессия VK Teams истекла — однократно обновляем её с сохранённым гостевым доступом"
                );
                match self.login_session(cache).await {
                    Ok(()) => match self.dispatch_call(cache, join_hash).await {
                        Ok(bundle) => {
                            if let Some(guest) = cache.guest.as_mut() {
                                guest.pending.clear();
                                guest.run_id.clear();
                            }
                            let _ = self.save_cache(cache);
                            Ok(bundle)
                        }
                        Err(second) => {
                            let acknowledged = second.api_rejected || second.can_retry();
                            Err(self.settle_failure(cache, second, acknowledged))
                        }
                    },
                    Err(login_failure) => Err(self.settle_failure(cache, login_failure, true)),
                }
            }
            Err(failure) => {
                let acknowledged = failure.api_rejected || failure.can_retry();
                Err(self.settle_failure(cache, failure, acknowledged))
            }
        }
    }

    async fn dispatch_call(
        &self,
        cache: &TeamsCache,
        join_hash: Option<&str>,
    ) -> Result<CallJoin, TeamsFailure> {
        let guest = cache
            .guest
            .as_ref()
            .ok_or_else(|| TeamsFailure::new("call", "RESPONSE"))?;
        let conversation_id = uuid::Uuid::new_v4().to_string();
        let session_key = guest.session_key.clone();
        let call_token = guest.call_token.clone();
        let fields: Vec<(&str, &str)> = match join_hash {
            Some(hash) => vec![
                ("method", "vchat.joinConversationByLink"),
                ("application_key", TEAMS_APP_KEY),
                ("format", "JSON"),
                ("session_key", session_key.as_str()),
                ("anonymToken", call_token.as_str()),
                ("joinLink", hash),
                ("isVideo", "false"),
                ("protocolVersion", "6"),
                ("capabilities", "2F7F"),
            ],
            None => vec![
                ("method", "vchat.startConversation"),
                ("application_key", TEAMS_APP_KEY),
                ("format", "JSON"),
                ("session_key", session_key.as_str()),
                ("anonymToken", call_token.as_str()),
                ("conversationId", conversation_id.as_str()),
                ("isVideo", "false"),
                ("protocolVersion", "6"),
                ("createJoinLink", "true"),
            ],
        };
        let value = self.post_form("call", TEAMS_CALLS_API, &fields).await?;
        let conversation = value
            .get("conversation_id")
            .or_else(|| value.get("id"))
            .and_then(scalar_string)
            .unwrap_or_else(|| join_hash.unwrap_or(&conversation_id).to_owned());
        let join_link = value
            .get("join_link")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if join_hash.is_none() && join_link.is_none() {
            return Err(TeamsFailure::api("turn", "RESPONSE", None));
        }
        parse_bundle(&value, &conversation, join_link)
            .map_err(|_| TeamsFailure::api("turn", "RESPONSE", None))
    }

    /// Reserve a local attempt slot before dispatching. The pending marker is
    /// persisted before the request goes out, so a crash or an uncertain
    /// response cannot silently replay the write.
    async fn reserve(
        &self,
        cache: &mut TeamsCache,
        stage: &'static str,
    ) -> Result<(), TeamsFailure> {
        let mut now = unix_ms();
        cache
            .attempts_ms
            .retain(|at| now.saturating_sub(*at) < ATTEMPT_WINDOW_MS);
        if let Some(failure) = pause_failure(cache, now, stage) {
            return Err(failure);
        }
        if cache.attempts_ms.len() >= MAX_ATTEMPTS {
            let oldest = cache.attempts_ms.first().copied().unwrap_or(now);
            let mut failure = TeamsFailure::new(stage, "LIMIT");
            failure.wait_ms = Some(oldest.saturating_add(ATTEMPT_WINDOW_MS).saturating_sub(now).max(1000));
            return Err(failure);
        }
        if let Some(last) = cache.attempts_ms.last().copied() {
            let wait = last.saturating_add(MIN_ATTEMPT_GAP_MS).saturating_sub(now);
            if wait > 0 {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                now = unix_ms();
            }
        }
        {
            let guest = cache.guest.get_or_insert_with(|| TeamsGuest::fresh(now));
            guest.pending = stage.to_owned();
            guest.run_id = self.run_id.clone();
            guest.at_ms = now;
        }
        cache.attempts_ms.push(now);
        self.save_cache(cache)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // HTTP transport
    // -----------------------------------------------------------------------

    async fn post_json(
        &self,
        stage: &'static str,
        url: &str,
        value: &Value,
        aim: Option<&str>,
    ) -> Result<Value, TeamsFailure> {
        let body =
            serde_json::to_string(value).map_err(|_| TeamsFailure::new(stage, "RESPONSE"))?;
        self.post_raw(stage, url, "application/json", body, aim).await
    }

    async fn post_form(
        &self,
        stage: &'static str,
        url: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value, TeamsFailure> {
        let body = {
            let mut serializer = form_urlencoded::Serializer::new(String::new());
            serializer.extend_pairs(fields.iter().copied());
            serializer.finish()
        };
        self.post_raw(
            stage,
            url,
            "application/x-www-form-urlencoded",
            body,
            None,
        )
        .await
    }

    async fn post_raw(
        &self,
        stage: &'static str,
        url: &str,
        content_type: &str,
        body: String,
        aim: Option<&str>,
    ) -> Result<Value, TeamsFailure> {
        // Fixed HTTPS destinations only. Never follow API redirects carrying
        // tokens (the client is built with `Policy::none()`).
        if url != TEAMS_CALLS_API && !url.starts_with(TEAMS_API) {
            return Err(TeamsFailure::new(stage, "RESPONSE"));
        }
        let mut headers = HeaderMap::with_capacity(8);
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type)
                .map_err(|_| TeamsFailure::new(stage, "RESPONSE"))?,
        );
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://myteam.mail.ru"));
        headers.insert(header::REFERER, HeaderValue::from_static("https://myteam.mail.ru/"));
        headers.insert(header::USER_AGENT, HeaderValue::from_static(TEAMS_USER_AGENT));
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        if let Some(aim) = aim {
            headers.insert(
                "X-Teams-Aimsid",
                HeaderValue::from_str(aim).map_err(|_| TeamsFailure::new(stage, "RESPONSE"))?,
            );
        }
        let response = self
            .client
            .post(url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|_| TeamsFailure::new(stage, "NETWORK"))?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if status.as_u16() == 429 {
            let mut failure = TeamsFailure::new(stage, "HTTP_429");
            failure.wait_ms = Some(
                retry_after
                    .as_deref()
                    .map(|value| parse_retry_after_ms(value, unix_ms()))
                    .unwrap_or(DEFAULT_RETRY_AFTER_MS)
                    .max(1000),
            );
            return Err(failure);
        }
        if !status.is_success() {
            return Err(TeamsFailure::new(stage, format!("HTTP_{}", status.as_u16())));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(TeamsFailure::new(stage, "RESPONSE"));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| TeamsFailure::new(stage, "RESPONSE"))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(TeamsFailure::new(stage, "RESPONSE"));
        }
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| TeamsFailure::new(stage, "RESPONSE"))?;
        if !value.is_object() {
            return Err(TeamsFailure::new(stage, "RESPONSE"));
        }
        if let Some((code, wait_ms, detail)) = envelope_error(&value) {
            let mut failure = TeamsFailure::api(stage, code, detail);
            failure.wait_ms = wait_ms;
            return Err(failure);
        }
        Ok(value)
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Validate and normalize a bare VK call join-link hash.
fn normalize_join_hash(input: &str) -> Result<String, TeamsFailure> {
    let trimmed = input.trim().trim_end_matches('/');
    let hash = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let valid = (3..=128).contains(&hash.len())
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(hash.to_owned())
    } else {
        Err(TeamsFailure::new("call", "API_1114"))
    }
}

/// Enforce the uncertain-write grace window before a new attempt.
fn check_pending(cache: &mut TeamsCache, now: u64) -> Result<(), TeamsFailure> {
    let Some(guest) = cache.guest.as_ref() else {
        return Ok(());
    };
    if guest.pending.is_empty() {
        return Ok(());
    }
    let elapsed = now.saturating_sub(guest.at_ms);
    if elapsed < PENDING_GRACE_MS {
        let mut failure = TeamsFailure::new("call", "RETRY_REQUIRED");
        failure.wait_ms = Some(PENDING_GRACE_MS - elapsed);
        return Err(failure);
    }
    let pending = guest.pending.clone();
    if pending == "guest" {
        // The anonymous guest creation itself is uncertain; use a fresh
        // identity instead of replaying it.
        cache.guest = None;
    } else if let Some(guest) = cache.guest.as_mut() {
        guest.pending.clear();
        guest.run_id.clear();
    }
    Ok(())
}

fn pause_failure(cache: &TeamsCache, now: u64, stage: &'static str) -> Option<TeamsFailure> {
    if now >= cache.pause_until_ms {
        return None;
    }
    let mut failure = TeamsFailure::new(stage, "LIMIT");
    failure.wait_ms = Some(cache.pause_until_ms.saturating_sub(now).max(1000));
    Some(failure)
}

/// Parse `Retry-After` (delta seconds; anything else falls back to a minute).
fn parse_retry_after_ms(value: &str, _now_ms: u64) -> u64 {
    let seconds = value.trim().parse::<u64>().ok().filter(|seconds| *seconds > 0);
    match seconds {
        Some(seconds) => seconds.saturating_mul(1000).min(24 * 60 * 60 * 1000),
        None => DEFAULT_RETRY_AFTER_MS,
    }
}

fn truncate_detail(value: &str) -> String {
    let trimmed = value.trim();
    let mut out: String = trimmed.chars().take(160).collect();
    if trimmed.chars().count() > 160 {
        out.push('…');
    }
    out
}

/// Extract a provider error from the different VK Teams / OK envelopes.
/// Returns `(code, wait_ms, detail)`.
fn envelope_error(value: &Value) -> Option<(String, Option<u64>, Option<String>)> {
    if let Some(code) = value.get("error_code").and_then(scalar_i64)
        && code != 0
    {
        let wait_ms = value
            .get("wait_millis")
            .and_then(scalar_i64)
            .filter(|wait| *wait > 0)
            .map(|wait| wait as u64);
        let detail = value
            .get("error_msg")
            .and_then(Value::as_str)
            .map(truncate_detail);
        return Some((format!("API_{code}"), wait_ms, detail));
    }
    let checks = [
        (
            value
                .get("status")
                .and_then(|status| status.get("code"))
                .and_then(scalar_i64),
            20000,
        ),
        (
            value
                .get("response")
                .and_then(|response| response.get("statusCode"))
                .and_then(scalar_i64),
            200,
        ),
        (
            value
                .get("response")
                .and_then(|response| response.get("status"))
                .and_then(|status| status.get("code"))
                .and_then(scalar_i64),
            200,
        ),
    ];
    for (code, success) in checks {
        if let Some(code) = code
            && code != 0
            && code != success
        {
            return Some((format!("API_{code}"), None, None));
        }
    }
    None
}

fn scalar_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse::<i64>().ok()))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("volna");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", random_hex(6)));
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "volna-teams-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn envelope_accepts_rapi_and_wim_success_codes() {
        let rapi = serde_json::json!({"status": {"code": 20000}, "results": {"token": "t"}});
        assert!(envelope_error(&rapi).is_none());
        let wim = serde_json::json!({"response": {"statusCode": 200, "data": {"aimsid": "a"}}});
        assert!(envelope_error(&wim).is_none());
        let ok = serde_json::json!({"session_key": "s"});
        assert!(envelope_error(&ok).is_none());
    }

    #[test]
    fn envelope_reports_api_errors_and_wait() {
        let rapi = serde_json::json!({"status": {"code": 40000}});
        let (code, wait, _) = envelope_error(&rapi).unwrap();
        assert_eq!(code, "API_40000");
        assert!(wait.is_none());

        let call = serde_json::json!({"error_code": 2, "error_msg": "busy", "wait_millis": 5000});
        let (code, wait, detail) = envelope_error(&call).unwrap();
        assert_eq!(code, "API_2");
        assert_eq!(wait, Some(5000));
        assert_eq!(detail.as_deref(), Some("busy"));

        let join = serde_json::json!({"error_code": 1114, "error_msg": "join_link.decode_error"});
        let (code, _, detail) = envelope_error(&join).unwrap();
        assert_eq!(code, "API_1114");
        assert_eq!(detail.as_deref(), Some("join_link.decode_error"));
    }

    #[test]
    fn retry_after_parses_seconds_and_defaults() {
        assert_eq!(parse_retry_after_ms("7", 0), 7000);
        assert_eq!(parse_retry_after_ms("0", 0), DEFAULT_RETRY_AFTER_MS);
        assert_eq!(parse_retry_after_ms("garbage", 0), DEFAULT_RETRY_AFTER_MS);
    }

    #[test]
    fn retry_classification_matches_uncertain_write_policy() {
        let mut network_call = TeamsFailure::new("call", "NETWORK");
        assert!(!network_call.can_retry());
        network_call.api_rejected = false;
        let mut busy_call = TeamsFailure::new("call", "API_2");
        assert!(busy_call.can_retry());
        busy_call.api_rejected = true;
        let mut rate = TeamsFailure::new("call", "HTTP_429");
        assert!(rate.can_retry());
        rate.wait_ms = Some(5000);
        let guest_network = TeamsFailure::new("guest", "NETWORK");
        assert!(!guest_network.can_retry());
        let session_network = TeamsFailure::new("session", "NETWORK");
        assert!(session_network.can_retry());
        let server = TeamsFailure::new("call", "HTTP_503");
        assert!(!server.can_retry());
        assert!(server.user_message().contains("временно недоступен"));
    }

    #[test]
    fn normalize_join_hash_accepts_bare_hash_and_link() {
        let hash = "42mGCitUYyudfW7XKYKNxTRbNWfGfV2Pik4Emx9HX0R7rpJQLAPN95l5";
        assert_eq!(normalize_join_hash(hash).unwrap(), hash);
        assert_eq!(
            normalize_join_hash(&format!("https://vk.com/call/join/{hash}")).unwrap(),
            hash
        );
        let failure = normalize_join_hash("bad hash!").unwrap_err();
        assert_eq!(failure.code, "API_1114");
        assert!(failure.user_message().contains("Ссылка на звонок"));
    }

    #[test]
    fn pending_grace_blocks_replay_then_resets_guest_or_call() {
        let mut cache = TeamsCache::default();
        let mut guest = TeamsGuest::fresh(1_000);
        guest.pending = "guest".to_owned();
        guest.at_ms = 10_000;
        cache.guest = Some(guest);

        let failure = check_pending(&mut cache, 30_000).unwrap_err();
        assert_eq!(failure.code, "RETRY_REQUIRED");
        assert_eq!(failure.wait_ms, Some(40_000));
        assert!(cache.guest.is_some());

        // After the grace window an uncertain guest creation starts a fresh identity.
        check_pending(&mut cache, 70_000).unwrap();
        assert!(cache.guest.is_none());

        // An uncertain conversation creation keeps the guest but clears pending.
        let mut guest = TeamsGuest::fresh(1_000);
        guest.device_id = "device".to_owned();
        guest.pending = "call".to_owned();
        guest.at_ms = 10_000;
        cache.guest = Some(guest);
        check_pending(&mut cache, 70_000).unwrap();
        let kept = cache.guest.as_ref().unwrap();
        assert_eq!(kept.device_id, "device");
        assert!(kept.pending.is_empty());
    }

    #[test]
    fn pause_failure_reports_remaining_wait() {
        let mut cache = TeamsCache::default();
        cache.pause_until_ms = 50_000;
        let failure = pause_failure(&cache, 20_000, "call").unwrap();
        assert_eq!(failure.code, "LIMIT");
        assert_eq!(failure.wait_ms, Some(30_000));
        assert!(pause_failure(&cache, 50_000, "call").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn reserve_enforces_attempt_limit() {
        let dir = temp_dir("limit");
        let api = TeamsApi::with_dir(dir.clone()).unwrap();
        let mut cache = TeamsCache::default();
        let now = unix_ms();
        cache.attempts_ms = (0..MAX_ATTEMPTS as u64)
            .map(|index| now.saturating_sub(index * 1000))
            .collect();
        let failure = api.reserve(&mut cache, "call").await.unwrap_err();
        assert_eq!(failure.code, "LIMIT");
        assert!(failure.wait_ms.unwrap() > 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reserve_marks_pending_and_survives_reload() {
        let dir = temp_dir("cache");
        let api = TeamsApi::with_dir(dir.clone()).unwrap();
        let mut cache = TeamsCache::default();
        api.reserve(&mut cache, "call").await.unwrap();
        assert_eq!(cache.attempts_ms.len(), 1);
        let guest = cache.guest.as_ref().unwrap();
        assert_eq!(guest.pending, "call");
        assert_eq!(guest.run_id, api.run_id);

        // Persisted cache is sealed and round-trips through a fresh instance.
        let raw = std::fs::read(dir.join(CACHE_FILE)).unwrap();
        assert!(!raw.windows(6).any(|window| window == b"pending"));
        let reloaded = TeamsApi::with_dir(dir.clone()).unwrap().load_cache();
        assert_eq!(reloaded.guest.as_ref().unwrap().pending, "call");
        assert_eq!(reloaded.attempts_ms.len(), 1);

        // Two reservations are spaced at least two seconds apart.
        api.save_cache(&cache).unwrap();
        let mut fresh = TeamsCache::default();
        let first = unix_ms();
        api.reserve(&mut fresh, "guest").await.unwrap();
        assert_eq!(fresh.attempts_ms[0], first);
        api.reserve(&mut fresh, "call").await.unwrap();
        assert!(fresh.attempts_ms[1].saturating_sub(fresh.attempts_ms[0]) >= MIN_ATTEMPT_GAP_MS);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_cache_is_ignored() {
        let dir = temp_dir("corrupt");
        let api = TeamsApi::with_dir(dir.clone()).unwrap();
        let cache = TeamsCache::default();
        api.save_cache(&cache).unwrap();
        std::fs::write(dir.join(CACHE_FILE), b"not a sealed cache").unwrap();
        let loaded = api.load_cache();
        assert!(loaded.guest.is_none());
        assert!(loaded.attempts_ms.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
