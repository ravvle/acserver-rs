//! ReportPlugin, without its Discord webhook: CSP players press Ctrl+Shift+S
//! to upload a replay clip, which is saved under `reports/` with a log of
//! the last ClipDurationSeconds of joins, leaves and chat; `/report <reason>`
//! then records the reason with it for moderators.

use parking_lot::Mutex;
use smart_default::SmartDefault;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::{Plugin, PluginRequest, PluginResponse, Server};
use crate::config::Config;
use crate::server::client::Client;

/// `!ReportConfiguration`.
#[derive(Debug, SmartDefault, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct ReportConfiguration {
    #[default(60)]
    pub clip_duration_seconds: u64,
    /// Ignored: reports are not posted to Discord.
    pub webhook_url: Option<String>,
    /// The address CSP uploads clips to, "host" or "host:port". Default:
    /// the server's public IP and HTTP_PORT, as in AssettoServer.
    pub server_address: Option<String>,
}

const REPORTS_DIR: &str = "reports";

/// Where AssettoServer looks up the server's public IP; `query` holds it.
const IP_API_URL: &str = "http://ip-api.com/json";

/// A clip must be this far apart from the same player's last one.
const MIN_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// Uploads are refused once `reports/` holds this much, until a moderator
/// clears it: each upload is a file of up to 64 MB.
const MAX_REPORTS_BYTES: u64 = 2 << 30;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct AuditClient {
    name: String,
    steam_id: u64,
    session_id: u8,
    car_model: String,
    skin: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct AuditEvent {
    /// Unix seconds.
    timestamp: u64,
    event_type: &'static str,
    client: AuditClient,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct AuditLog {
    timestamp: u64,
    entry_list: Vec<AuditClient>,
    events: Vec<AuditEvent>,
}

/// A player's last uploaded clip.
struct Replay {
    id: String,
    submitted: bool,
}

/// Tracks per-GUID rate limits and total bytes in `reports/` atomically
/// across `admit` and `upload`.
struct UploadQuota {
    /// When each guid last uploaded, kept across reconnects so rejoining
    /// does not lift `MIN_REPORT_INTERVAL`. Entries older than it are pruned.
    last_upload: HashMap<u64, SystemTime>,
    /// Cached byte count of `reports/`, initialized once at startup and updated
    /// on writes (refreshed on disk only if full, inside `spawn_blocking`).
    stored_bytes: u64,
}

pub struct Report {
    cfg: ReportConfiguration,
    /// In the upload URL, so only CSP (told it in the extra options) uploads.
    key: String,
    http_port: u16,
    /// `Config::public_ip`: the upload host without a ServerAddress.
    public_ip: Option<std::net::IpAddr>,
    events: Mutex<VecDeque<AuditEvent>>,
    /// By guid.
    replays: Mutex<HashMap<u64, Replay>>,
    quota: Mutex<UploadQuota>,
}

/// The bytes under `dir`, not following links.
fn dir_bytes(dir: &std::path::Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn audit_client(server: &Server, client: &Client) -> AuditClient {
    let id = client.identity();
    let (car_model, skin) =
        server.entry_cars[usize::from(id.session_id)].read(|s| (s.model.clone(), s.skin.clone()));
    AuditClient {
        name: id.name.clone(),
        steam_id: id.steam_id(),
        session_id: id.session_id,
        car_model,
        skin,
    }
}

impl Report {
    pub fn new(server_cfg: &Config, cfg: ReportConfiguration) -> anyhow::Result<Report> {
        if cfg.webhook_url.as_deref().is_some_and(|u| !u.is_empty()) {
            tracing::warn!(
                "ReportPlugin: WebhookUrl is ignored; reports are saved under reports/ only"
            );
        }
        if !server_cfg.extra.enable_csp {
            anyhow::bail!("ReportPlugin needs EnableCSP");
        }
        std::fs::create_dir_all(REPORTS_DIR)?;
        let stored_bytes = dir_bytes(std::path::Path::new(REPORTS_DIR));
        Ok(Report {
            cfg,
            key: format!("{:032x}", rand::random::<u128>()),
            http_port: server_cfg.server.http_port,
            public_ip: server_cfg.public_ip,
            events: Mutex::new(VecDeque::new()),
            replays: Mutex::new(HashMap::new()),
            quota: Mutex::new(UploadQuota {
                last_upload: HashMap::new(),
                stored_bytes,
            }),
        })
    }

    /// The host and port CSP uploads to. CSP fills `{ServerIP}` into
    /// `[SCRIPT_*]` URLs but not into `[REPLAY_CLIPS]`, so the placeholder is
    /// only the last resort.
    fn upload_host(&self) -> String {
        match (&self.cfg.server_address, self.public_ip) {
            (Some(address), _) if address.contains(':') => address.clone(),
            (Some(address), _) => format!("{address}:{}", self.http_port),
            (None, Some(ip)) => std::net::SocketAddr::new(ip, self.http_port).to_string(),
            (None, None) => "{ServerIP}:{ServerHTTPPort}".to_string(),
        }
    }

    fn record(&self, event: AuditEvent) {
        let mut events = self.events.lock();
        events.push_back(event);
        let horizon = unix(SystemTime::now()).saturating_sub(self.cfg.clip_duration_seconds);
        while events.front().is_some_and(|e| e.timestamp < horizon) {
            events.pop_front();
        }
    }

    /// Validates method, client identity, upload key, and peer IP.
    fn check_auth(
        &self,
        server: &Server,
        request: &PluginRequest,
    ) -> Result<Arc<Client>, PluginResponse> {
        if request.method != "POST" {
            return Err(PluginResponse::status(405));
        }
        let id = request
            .headers
            .get("x-car-index")
            .and_then(|v| v.trim().parse::<u8>().ok());
        let Some(client) = id.and_then(|id| server.client_in(id)) else {
            return Err(PluginResponse::status(400));
        };
        let key_ok = request
            .query
            .get("key")
            .is_some_and(|k| crate::server::secret_equal(&k.to_ascii_lowercase(), &self.key));
        let same_host = request
            .peer
            .is_some_and(|ip| ip.is_loopback() || ip == client.peer.ip());
        if !key_ok || !same_host {
            return Err(PluginResponse::status(403));
        }
        Ok(client)
    }

    /// Runs before the body is read: authenticates and atomically reserves the
    /// per-GUID cooldown and an in-flight slot so concurrent requests cannot
    /// bypass `MIN_REPORT_INTERVAL` or buffer unbounded RAM.
    fn check_admit(
        &self,
        server: &Server,
        request: &PluginRequest,
    ) -> Result<Arc<Client>, PluginResponse> {
        let client = self.check_auth(server, request)?;
        let guid = client.identity().steam_id();
        let now = SystemTime::now();
        let mut q = self.quota.lock();
        q.last_upload
            .retain(|_, at| now.duration_since(*at).unwrap_or_default() < MIN_REPORT_INTERVAL);
        if q.last_upload.contains_key(&guid) {
            drop(q);
            server.send_chat_to(
                &client,
                "Please wait a moment before submitting another replay.",
            );
            return Err(PluginResponse::status(429));
        }
        if q.stored_bytes >= MAX_REPORTS_BYTES {
            tracing::warn!(
                dir = REPORTS_DIR,
                "replay refused: the reports folder is full"
            );
            return Err(PluginResponse::status(507));
        }
        q.last_upload.insert(guid, now);
        Ok(client)
    }

    fn upload(&self, server: &Server, request: &PluginRequest) -> PluginResponse {
        let client = match self.check_auth(server, request) {
            Ok(client) => client,
            Err(refusal) => return refusal,
        };
        let guid = client.identity().steam_id();
        let now = SystemTime::now();
        let base = std::path::Path::new(REPORTS_DIR);
        let body_len = request.body.len() as u64;
        {
            let q = self.quota.lock();
            if q.stored_bytes.saturating_add(body_len) > MAX_REPORTS_BYTES {
                // Re-scan disk once in case a moderator cleared old reports.
                drop(q);
                let actual = dir_bytes(base);
                let mut q = self.quota.lock();
                q.stored_bytes = actual;
                if q.stored_bytes.saturating_add(body_len) > MAX_REPORTS_BYTES {
                    tracing::warn!(
                        dir = REPORTS_DIR,
                        "replay refused: the reports folder is full"
                    );
                    return PluginResponse::status(507);
                }
            }
        }
        let replay_id = format!("{:032x}", rand::random::<u128>());
        let log = AuditLog {
            timestamp: unix(now),
            entry_list: server
                .connected_clients()
                .iter()
                .map(|c| audit_client(server, c))
                .collect(),
            events: self.events.lock().iter().cloned().collect(),
        };
        let json = serde_json::to_string_pretty(&log).unwrap_or_default();
        let json_len = json.len() as u64;
        let written = std::fs::write(base.join(format!("{replay_id}.zip")), &request.body)
            .and_then(|_| std::fs::write(base.join(format!("{replay_id}.json")), json));
        if let Err(err) = written {
            tracing::error!(%err, "saving a replay clip failed");
            return PluginResponse::status(500);
        }
        {
            let mut q = self.quota.lock();
            q.stored_bytes = q.stored_bytes.saturating_add(body_len + json_len);
        }
        self.replays.lock().insert(
            guid,
            Replay {
                id: replay_id.clone(),
                submitted: false,
            },
        );
        tracing::info!(name = client.name(), id = %replay_id, "replay received");
        server.send_chat_to(&client, "Replay received.");
        server.send_chat_to(
            &client,
            "Use /report <reason> to submit this replay to moderators.",
        );
        PluginResponse::status(200)
    }
}

impl Plugin for Report {
    fn name(&self) -> &'static str {
        "ReportPlugin"
    }

    fn extra_options(&self) -> String {
        let host = self.upload_host();
        format!(
            "\r\n[REPLAY_CLIPS]\r\nUPLOAD_URL = 'http://{host}/report?key={}'\r\nDURATION = {}\r\n",
            self.key, self.cfg.clip_duration_seconds
        )
    }

    fn on_first_update(&self, server: &Arc<Server>, client: &Arc<Client>) {
        self.record(AuditEvent {
            timestamp: unix(SystemTime::now()),
            event_type: "PlayerConnected",
            client: audit_client(server, client),
            message: None,
        });
    }

    fn on_disconnect(&self, server: &Server, client: &Client) {
        self.record(AuditEvent {
            timestamp: unix(SystemTime::now()),
            event_type: "PlayerDisconnected",
            client: audit_client(server, client),
            message: None,
        });
        self.replays.lock().remove(&client.identity().steam_id());
    }

    fn on_chat(&self, server: &Arc<Server>, client: &Arc<Client>, message: &str) -> bool {
        self.record(AuditEvent {
            timestamp: unix(SystemTime::now()),
            event_type: "ChatMessage",
            client: audit_client(server, client),
            message: Some(message.to_string()),
        });
        true
    }

    fn on_command(
        &self,
        _server: &Arc<Server>,
        client: &Arc<Client>,
        cmd: &str,
        args: &[&str],
    ) -> Option<String> {
        if cmd != "report" {
            return None;
        }
        let reason = args.join(" ");
        let guid = client.identity().steam_id();
        let replay_id = {
            let mut replays = self.replays.lock();
            let Some(replay) = replays.get_mut(&guid) else {
                return Some(
                    "No replay submitted! Press Ctrl+Shift+S to send a replay (CSP 0.1.76+ required)"
                        .to_string(),
                );
            };
            if replay.submitted {
                return Some("You have already submitted your last replay.".to_string());
            }
            replay.submitted = true;
            replay.id.clone()
        };
        let path = std::path::Path::new(REPORTS_DIR).join(format!("{replay_id}.report.txt"));
        let body = format!(
            "Reporter: {} ({})\nReason: {reason}\n",
            client.name(),
            client.identity().guid
        );
        if let Err(err) = std::fs::write(&path, &body) {
            tracing::error!(%err, "saving a report failed");
            if let Some(replay) = self.replays.lock().get_mut(&guid)
                && replay.id == replay_id
            {
                replay.submitted = false;
            }
            return Some("Your report could not be saved.".to_string());
        }
        self.quota.lock().stored_bytes = self
            .quota
            .lock()
            .stored_bytes
            .saturating_add(body.len() as u64);
        tracing::info!(name = client.name(), id = %replay_id, reason, "report received");
        Some("Your report has been submitted.".to_string())
    }

    fn owns_path(&self, path: &str) -> bool {
        path == "/report"
    }

    fn admit(&self, server: &Arc<Server>, request: &PluginRequest) -> Option<PluginResponse> {
        if request.path != "/report" {
            return None;
        }
        self.check_admit(server, request).err()
    }

    fn http(&self, server: &Arc<Server>, request: &PluginRequest) -> Option<PluginResponse> {
        if request.path != "/report" {
            return None;
        }
        Some(self.upload(server, request))
    }
}

/// The server's public IP from ip-api.com, as AssettoServer finds it.
pub(super) async fn lookup_public_ip() -> Option<std::net::IpAddr> {
    #[derive(Deserialize)]
    struct IpApi {
        query: std::net::IpAddr,
    }
    let lookup = async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        client
            .get(IP_API_URL)
            .send()
            .await?
            .error_for_status()?
            .json::<IpApi>()
            .await
    };
    match lookup.await {
        Ok(reply) => {
            tracing::info!(ip = %reply.query, "ReportPlugin: clips upload to the public IP");
            Some(reply.query)
        }
        Err(err) => {
            tracing::warn!(
                %err,
                "ReportPlugin: public IP lookup failed; set ServerAddress in !ReportConfiguration or clip uploads may fail"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(server_address: Option<&str>, public_ip: Option<&str>) -> Report {
        Report {
            cfg: ReportConfiguration {
                server_address: server_address.map(str::to_string),
                ..ReportConfiguration::default()
            },
            key: String::new(),
            http_port: 8081,
            public_ip: public_ip.map(|ip| ip.parse().expect("ip")),
            events: Mutex::new(VecDeque::new()),
            replays: Mutex::new(HashMap::new()),
            quota: Mutex::new(UploadQuota {
                last_upload: HashMap::new(),
                stored_bytes: 0,
            }),
        }
    }

    #[test]
    fn upload_host_prefers_server_address_then_public_ip() {
        let host = |address, ip| report(address, ip).upload_host();
        assert_eq!(host(Some("lan:9000"), Some("1.2.3.4")), "lan:9000");
        assert_eq!(host(Some("lan"), Some("1.2.3.4")), "lan:8081");
        assert_eq!(host(None, Some("1.2.3.4")), "1.2.3.4:8081");
        assert_eq!(host(None, Some("2001:db8::1")), "[2001:db8::1]:8081");
        assert_eq!(host(None, None), "{ServerIP}:{ServerHTTPPort}");
    }
}
