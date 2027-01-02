// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Minimal VK Calls API client used by chat rooms.
//!
//! Flow (VK requires a logged-in account since December 2026):
//!   `messages.getCallToken` (access token) -> OK `auth.anonymLogin`
//!   -> OK `vchat.startConversation` (owner, creates the call + join link)
//!   -> OK `vchat.joinConversationByLink` (any participant).
//! The join response carries the signaling WebSocket endpoint (`endpoint`,
//! `token`, `device_idx`, `client_type`) and TURN credentials (`turn_server`).

use super::credentials::{TurnCredentials, parse_turn_credentials};
use primp::{Impersonate, ImpersonateOS};
use anyhow::{Context, Result, bail};
use primp::{
    Client,
    header::{self, HeaderMap, HeaderValue},
};
use serde_json::Value;
use std::time::Duration;
use url::form_urlencoded;

const VK_API_VERSION: &str = "5.285";
const VK_CLIENT_ID: &str = "6287487";
/// Anonymous VK Calls path (same as vk-turn-proxy's `vkcalls` mode).
const VK_CALLS_API_HOST: &str = "api.vk.me";
const VK_CALLS_API_VERSION: &str = "5.276";
const VK_CALLS_CLIENT_ID: &str = "8093730";
const OK_APPLICATION_KEY: &str = "CGMMEJLGDIHBABABA";
const DEFAULT_OK_API: &str = "https://calls.okcdn.ru/fb.do";
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// Everything needed to join the VK call's media/signaling plane.
#[derive(Clone)]
pub struct CallJoin {
    /// Signaling WebSocket URL (already contains token/identity query params).
    pub endpoint: String,
    /// Signaling join token.
    pub token: String,
    /// Device index returned by VK (optional).
    pub device_idx: String,
    /// Client type returned by VK (usually `VK`).
    pub client_type: String,
    /// TURN credentials for relay allocations.
    pub turn: TurnCredentials,
    /// Conversation id (for diagnostics).
    pub conversation_id: String,
    /// Canonical join link when the call was created by us.
    pub join_link: Option<String>,
}

pub struct VkApi {
    client: Client,
}

#[derive(Clone, Copy)]
enum Site {
    Vk,
    Ok,
}

impl VkApi {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .impersonate(Impersonate::Chrome)
            .impersonate_os(ImpersonateOS::Windows)
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8))
            .redirect(primp::redirect::Policy::limited(5))
            .dns_resolver(crate::net::dns::global())
            .build()
            .context("не удалось создать HTTP-клиент для VK")?;
        Ok(Self { client })
    }

    /// Step 1-2: access token -> OK session (`api_url`, `session_key`).
    async fn open_session(&self, access_token: &str) -> Result<(String, String)> {
        let token_response = retry(3, || async {
            post_form(
                &self.client,
                &format!(
                    "https://api.vk.ru/method/messages.getCallToken?v={VK_API_VERSION}&client_id={VK_CLIENT_ID}"
                ),
                &[("env", "production"), ("access_token", access_token)],
                Site::Vk,
            )
            .await
        })
        .await
        .context("messages.getCallToken")?;
        check_api_error(&token_response)?;
        let response = token_response
            .get("response")
            .context("messages.getCallToken: нет ответа")?;
        let call_token = required_string(response, "token")?;
        let api_url = validated_api_url(
            response
                .get("api_base_url")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_OK_API),
        )?;
        let device_id = format!("volna-chat-{}", crate::rooms::crypto::random_hex(12));
        let session_data = serde_json::json!({
            "version": 3,
            "device_id": device_id,
            "client_version": "1.0.1",
            "client_type": "SDK_JS",
            "auth_token": call_token,
        })
        .to_string();
        let login = retry(3, || async {
            post_form(
                &self.client,
                &api_url,
                &[
                    ("session_data", session_data.as_str()),
                    ("device_id", device_id.as_str()),
                    ("verification_supported", "true"),
                    ("verification_supported_v", "1"),
                    ("client", "test"),
                    ("gen_token", "true"),
                    ("method", "auth.anonymLogin"),
                    ("format", "JSON"),
                    ("application_key", OK_APPLICATION_KEY),
                ],
                Site::Ok,
            )
            .await
        })
        .await
        .context("auth.anonymLogin")?;
        check_api_error(&login)?;
        let session_key = required_string(&login, "session_key")?.to_owned();
        Ok((api_url, session_key))
    }

    /// Create a new VK call (owner) and return its join bundle.
    pub async fn create_call(&self, access_token: &str) -> Result<CallJoin> {
        let (api_url, session_key) = self.open_session(access_token).await?;
        let conversation_id = uuid::Uuid::new_v4().to_string();
        let payload = serde_json::json!({
            "is_video": false,
            "with_join_link": true,
            "join_by_link": true,
            "community_user_id": 0,
            "caller_app_id": 6287487,
        })
        .to_string();
        let created = retry(3, || async {
            let value = post_form(
                &self.client,
                &api_url,
                &[
                    ("conversationId", conversation_id.as_str()),
                    ("isVideo", "false"),
                    ("protocolVersion", "6"),
                    ("createJoinLink", "true"),
                    ("payload", payload.as_str()),
                    ("onlyAdminCanShareMovie", "false"),
                    ("externalIds", ""),
                    ("method", "vchat.startConversation"),
                    ("format", "JSON"),
                    ("application_key", OK_APPLICATION_KEY),
                    ("session_key", session_key.as_str()),
                ],
                Site::Ok,
            )
            .await?;
            check_api_error(&value)?;
            Ok(value)
        })
        .await
        .context("vchat.startConversation")?;

        let join_link = created
            .get("join_link")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.trim().to_string());
        // The creation response usually already carries the full join bundle.
        if let Ok(bundle) = parse_bundle(&created, &conversation_id, join_link.clone()) {
            return Ok(bundle);
        }
        let hash = join_link
            .as_deref()
            .and_then(call_join_hash)
            .context("vchat.startConversation не вернул join_link")?
            .to_owned();
        let mut bundle = self.join_by_link(access_token, &hash).await?;
        bundle.join_link = join_link;
        Ok(bundle)
    }

    /// Join an existing VK call by its join-link hash.
    pub async fn join_by_link(&self, access_token: &str, join_hash: &str) -> Result<CallJoin> {
        let (api_url, session_key) = self.open_session(access_token).await?;
        let joined = retry(3, || async {
            let value = post_form(
                &self.client,
                &api_url,
                &[
                    ("joinLink", join_hash),
                    ("isVideo", "false"),
                    ("protocolVersion", "5"),
                    ("capabilities", "2F7F"),
                    ("method", "vchat.joinConversationByLink"),
                    ("format", "JSON"),
                    ("application_key", OK_APPLICATION_KEY),
                    ("session_key", session_key.as_str()),
                ],
                Site::Ok,
            )
            .await?;
            check_api_error(&value)?;
            Ok(value)
        })
        .await
        .context("vchat.joinConversationByLink")?;
        let conversation_id = joined
            .get("conversation_id")
            .or_else(|| joined.get("id"))
            .and_then(scalar_string)
            .unwrap_or_else(|| join_hash.to_owned());
        parse_bundle(&joined, &conversation_id, None)
    }

    /// Join a VK call anonymously by its join-link hash — the same path
    /// `vk-turn-proxy` uses for TURN credentials, but keeping the signaling
    /// bundle too:
    ///
    /// `auth.getAnonymToken` -> `messages.getCallPreview` ->
    /// `messages.getAnonymCallToken` -> OK `auth.anonymLogin` ->
    /// OK `vchat.joinConversationByLink` with `anonymToken`.
    ///
    /// No VK account or access token is required.
    pub async fn join_by_link_anonymous(&self, join_hash: &str) -> Result<CallJoin> {
        let device_id = uuid::Uuid::new_v4().to_string();
        let name = crate::support::names::generate_name();
        let link_url = query_escape(&format!("https://vk.com/call/join/{join_hash}"));
        let name_encoded = query_escape(&name);

        let step1 = format!(
            "https://{VK_CALLS_API_HOST}/method/auth.getAnonymToken?v={VK_CALLS_API_VERSION}&client_id={VK_CALLS_CLIENT_ID}&link={link_url}&device_id={device_id}&anonymName={name_encoded}&lang=en"
        );
        let response1 = retry(3, || post_empty(&self.client, &step1))
            .await
            .context("auth.getAnonymToken")?;
        check_api_error(&response1)?;
        let anonymous_token = nested_str(&response1, &["response", "token"])?;
        let anonymous_token_encoded = query_escape(anonymous_token);

        let step2 = format!(
            "https://{VK_CALLS_API_HOST}/method/messages.getCallPreview?v={VK_CALLS_API_VERSION}&anonymous_token={anonymous_token_encoded}&device_id={device_id}&extended=1&fields=first_name,last_name,photo_200&lang=en&link={link_url}"
        );
        let response2 = retry(3, || post_empty(&self.client, &step2))
            .await
            .context("messages.getCallPreview")?;
        check_api_error(&response2)?;
        let user_id = response2
            .get("response")
            .and_then(|value| value.get("user_id"))
            .and_then(scalar_string)
            .context("messages.getCallPreview: нет user_id")?;
        let secret = nested_str(&response2, &["response", "secret"])?;

        let step3 = format!(
            "https://{VK_CALLS_API_HOST}/method/messages.getAnonymCallToken?v={VK_CALLS_API_VERSION}&anonymous_token={anonymous_token_encoded}&device_id={device_id}&link={link_url}&name={name_encoded}&user_id={user_id}&secret={}&lang=en",
            query_escape(secret)
        );
        let response3 = retry(3, || post_empty(&self.client, &step3))
            .await
            .context("messages.getAnonymCallToken")?;
        check_api_error(&response3)?;
        let ok_anonymous_token = nested_str(&response3, &["response", "token"])?;

        let ok_device_id = uuid::Uuid::new_v4().to_string();
        let session_data = serde_json::json!({
            "version": 2,
            "device_id": ok_device_id,
            "client_version": "1.0.1",
        })
        .to_string();
        let login = retry(3, || async {
            post_form(
                &self.client,
                DEFAULT_OK_API,
                &[
                    ("session_data", session_data.as_str()),
                    ("method", "auth.anonymLogin"),
                    ("format", "JSON"),
                    ("application_key", OK_APPLICATION_KEY),
                ],
                Site::Ok,
            )
            .await
        })
        .await
        .context("auth.anonymLogin")?;
        check_api_error(&login)?;
        let session_key = required_string(&login, "session_key")?;

        let joined = retry(3, || async {
            post_form(
                &self.client,
                DEFAULT_OK_API,
                &[
                    ("joinLink", join_hash),
                    ("isVideo", "false"),
                    ("protocolVersion", "5"),
                    ("capabilities", "2F7F"),
                    ("anonymToken", ok_anonymous_token),
                    ("method", "vchat.joinConversationByLink"),
                    ("format", "JSON"),
                    ("application_key", OK_APPLICATION_KEY),
                    ("session_key", session_key),
                ],
                Site::Ok,
            )
            .await
        })
        .await
        .context("vchat.joinConversationByLink (анонимно)")?;
        check_api_error(&joined)?;
        let conversation_id = joined
            .get("conversation_id")
            .or_else(|| joined.get("id"))
            .and_then(scalar_string)
            .unwrap_or_else(|| join_hash.to_owned());
        parse_bundle(&joined, &conversation_id, None)
    }

    /// Join a VK call by link. Uses the account token when present; without a
    /// token tries the anonymous path (VK disabled it in December 2026 with
    /// error 960 — the error is translated into an actionable message).
    pub async fn join_by_link_any(
        &self,
        access_token: Option<&str>,
        join_hash: &str,
    ) -> Result<CallJoin> {
        let token = access_token.map(str::trim).filter(|value| !value.is_empty());
        match token {
            Some(token) => self.join_by_link(token, join_hash).await,
            None => match self.join_by_link_anonymous(join_hash).await {
                Ok(bundle) => Ok(bundle),
                Err(error) => {
                    let text = format!("{error:#}");
                    if is_anonymous_disabled(&text) {
                        Err(anyhow::anyhow!(
                            "VK отключил анонимное подключение к звонкам (ошибка 960). Войдите в VK и повторите."
                        ))
                    } else {
                        Err(error).context("анонимное подключение к VK-звонку")
                    }
                }
            },
        }
    }
}

pub(super) fn parse_bundle(
    value: &Value,
    conversation_id: &str,
    join_link: Option<String>,
) -> Result<CallJoin> {
    let endpoint = value
        .get("endpoint")
        .and_then(Value::as_str)
        .filter(|endpoint| {
            endpoint.starts_with("wss://") || endpoint.starts_with("ws://")
        })
        .context("VK не вернул signaling endpoint")?
        .to_string();
    let token = required_string(value, "token")?.to_owned();
    let device_idx = value
        .get("device_idx")
        .and_then(scalar_string)
        .unwrap_or_else(|| "0".to_owned());
    let client_type = value
        .get("client_type")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("VK")
        .to_owned();
    let turn = parse_turn_credentials(value).context("VK не вернул TURN-сервер")?;
    Ok(CallJoin {
        endpoint,
        token,
        device_idx,
        client_type,
        turn,
        conversation_id: conversation_id.to_owned(),
        join_link,
    })
}

fn call_join_hash(link: &str) -> Option<&str> {
    let trimmed = link.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let hash = trimmed.rsplit('/').next().unwrap_or(trimmed);
    (!hash.is_empty()).then_some(hash)
}

async fn retry<F, Fut>(attempts: usize, mut request: F) -> Result<Value>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let mut last_error = None;
    for attempt in 0..attempts {
        match request().await {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("запрос не выполнен")))
}

async fn post_form(
    client: &Client,
    endpoint: &str,
    fields: &[(&str, &str)],
    site: Site,
) -> Result<Value> {
    let body = form_body(fields);
    let response = client
        .post(endpoint)
        .headers(headers(site)?)
        .body(body)
        .send()
        .await
        .context("HTTP-запрос")?;
    let status = response.status();
    if let Some(length) = response.content_length()
        && length > MAX_RESPONSE_BYTES as u64
    {
        bail!("слишком большой HTTP-ответ");
    }
    let bytes = response.bytes().await.context("чтение HTTP-ответа")?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        bail!("слишком большой HTTP-ответ");
    }
    if !status.is_success() {
        bail!("HTTP {status}");
    }
    serde_json::from_slice(&bytes).context("некорректный JSON-ответ")
}

/// POST with an empty body (anonymous VK Calls methods use query params only).
async fn post_empty(client: &Client, endpoint: &str) -> Result<Value> {
    let mut headers = HeaderMap::with_capacity(3);
    headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
    headers.insert(
        header::ACCEPT_LANGUAGE,
        HeaderValue::from_static("ru,en;q=0.9"),
    );
    let response = client
        .post(endpoint)
        .headers(headers)
        .body(String::new())
        .send()
        .await
        .context("HTTP-запрос")?;
    let status = response.status();
    let bytes = response.bytes().await.context("чтение HTTP-ответа")?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        bail!("слишком большой HTTP-ответ");
    }
    if !status.is_success() {
        bail!("HTTP {status}");
    }
    serde_json::from_slice(&bytes).context("некорректный JSON-ответ")
}

fn nested_str<'a>(value: &'a Value, path: &[&str]) -> Result<&'a str> {
    let mut current = value;
    for key in path {
        current = current
            .get(*key)
            .with_context(|| format!("нет поля {}", path.join(".")))?;
    }
    current
        .as_str()
        .filter(|text| !text.is_empty())
        .with_context(|| format!("нет поля {}", path.join(".")))
}

fn query_escape(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b' ' => output.push('+'),
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => {
                output.push('%');
                output.push(HEX[(byte >> 4) as usize] as char);
                output.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    output
}

/// VK's response to anonymous call joins since December 2026:
/// `API 960: Call requires auth: anonymous calls are disabled`.
fn is_anonymous_disabled(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("anonymous calls are disabled")
        || lower.contains("api 960")
        || lower.contains("error_code=960")
        || lower.contains("error_code: 960")
}

fn form_body(fields: &[(&str, &str)]) -> String {
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    serializer.extend_pairs(fields.iter().copied());
    serializer.finish()
}

fn headers(site: Site) -> Result<HeaderMap> {
    let mut headers = HeaderMap::with_capacity(10);
    headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, deflate, br, zstd"),
    );
    headers.insert(
        header::ACCEPT_LANGUAGE,
        HeaderValue::from_static("ru,en;q=0.9"),
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    headers.insert(header::ORIGIN, HeaderValue::from_static("https://vk.ru"));
    headers.insert(header::REFERER, HeaderValue::from_static("https://vk.ru/"));
    headers.insert("sec-fetch-mode", HeaderValue::from_static("cors"));
    headers.insert("sec-fetch-dest", HeaderValue::from_static("empty"));
    headers.insert(
        "sec-fetch-site",
        HeaderValue::from_static(match site {
            Site::Vk => "same-site",
            Site::Ok => "cross-site",
        }),
    );
    Ok(headers)
}

fn check_api_error(value: &Value) -> Result<()> {
    if let Some(error) = value.get("error")
        && !error.is_null()
        && error != false
    {
        let code = error
            .get("error_code")
            .or_else(|| error.get("code"))
            .and_then(scalar_string)
            .unwrap_or_else(|| "unknown".to_owned());
        let message = error
            .get("error_msg")
            .or_else(|| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("API error");
        bail!("API {code}: {message}");
    }
    if let Some(code) = value.get("error_code").and_then(scalar_string)
        && code != "0"
    {
        let message = value
            .get("error_msg")
            .and_then(Value::as_str)
            .unwrap_or("API error");
        bail!("API {code}: {message}");
    }
    Ok(())
}

fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("нет поля {key}"))
}

pub(super) fn scalar_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_i64().map(|value| value.to_string()))
        .or_else(|| value.as_u64().map(|value| value.to_string()))
}

fn validated_api_url(value: &str) -> Result<String> {
    let mut parsed = url::Url::parse(value).context("некорректный api_base_url")?;
    let host = parsed.host_str().unwrap_or_default();
    let allowed_host = host == "api.ok.ru" || host == "okcdn.ru" || host.ends_with(".okcdn.ru");
    let allowed_path = matches!(parsed.path(), "" | "/" | "/fb.do");
    if parsed.scheme() != "https"
        || !allowed_host
        || !allowed_path
        || parsed.username() != ""
        || parsed.password().is_some()
        || parsed.port_or_known_default() != Some(443)
        || parsed.fragment().is_some()
        || parsed.query().is_some()
    {
        bail!("недопустимый api_base_url");
    }
    parsed.set_path("/fb.do");
    Ok(parsed.to_string())
}
