//! The requests the app makes to vpkeditor.xyz, which decides what a build needs and makes it.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_BUFFER_SIZE: usize = 1 << 20;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pack {
    pub pack_id: String,
    pub name: String,
    /// Every workshop item the pack is published as.
    #[serde(default)]
    pub workshop_ids: Vec<u64>,
    pub updated_at: String,
}

/// Describes the installed build and asks what should replace it.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRequest {
    pub workshop_id: u64,
    pub job_id: Option<String>,
    pub sha256: Option<String>,
    pub recipe: Option<Value>,
    /// The build is no longer on the PC.
    pub missing: bool,
    /// Only say whether there is an update.
    #[serde(rename = "check")]
    pub check_only: bool,
    #[serde(rename = "steamUpdatedAt")]
    pub steam_release: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStatus {
    Current,
    /// Steam has a release the site is still fetching.
    Waiting,
    Outdated,
    Queued,
    #[serde(other)]
    NeedsEditor,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateResponse {
    pub status: UpdateStatus,
    pub detail: Option<String>,
    pub job_id: Option<String>,
    #[serde(default)]
    pub skipped: Vec<String>,
    pub pack: Pack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    Completed,
    Failed,
    Cancelled,
    #[serde(other)]
    InProgress,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Build {
    pub status: BuildStatus,
    #[serde(default)]
    pub progress: f64,
    pub error: Option<String>,
    pub sha256: Option<String>,
}

/// Failures the app reacts to instead of only showing them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiError {
    SignedOut,
    BuildNotFound,
    TooManyBuilds,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SignedOut => "Sign in to keep your build up to date.",
            Self::TooManyBuilds => "The site is still busy with your other builds.",
            Self::BuildNotFound => "The site no longer has this build.",
        })
    }
}

impl std::error::Error for ApiError {}

pub trait Api {
    fn packs(&self) -> Result<Vec<Pack>>;
    fn request_update(&self, request: &UpdateRequest) -> Result<UpdateResponse>;
    fn build(&self, job_id: &str) -> Result<Build>;
    /// Saves a finished build and returns its SHA-256. `on_progress` receives percentages.
    fn download(&self, job_id: &str, to: &Path, on_progress: &dyn Fn(u8)) -> Result<String>;
}

pub struct ApiClient {
    base_url: String,
    key: Option<String>,
    agent: ureq::Agent,
}

impl ApiClient {
    pub fn new(base_url: &str, key: Option<String>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .https_only(!is_on_this_pc(base_url))
            .user_agent(concat!("VpkEditorDesktop/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout_read(READ_TIMEOUT)
            .build();
        Self { base_url: base_url.trim_end_matches('/').to_string(), key, agent }
    }

    fn send(&self, method: &str, path: &str, body: Option<Value>) -> Result<ureq::Response> {
        let url = format!("{}{path}", self.base_url);
        let mut request = self.agent.request(method, &url);
        if let Some(key) = &self.key {
            request = request.set("Authorization", &format!("Bearer {key}"));
        }
        let result = match body {
            Some(body) => request.send_json(body),
            None => request.call(),
        };
        match result {
            Ok(response) => Ok(response),
            Err(ureq::Error::Status(status, response)) => Err(self.error(path, status, response)),
            Err(error) => bail!("The site could not be reached ({}).", error.kind()),
        }
    }

    fn error(&self, path: &str, status: u16, response: ureq::Response) -> anyhow::Error {
        match status {
            401 => return ApiError::SignedOut.into(),
            403 if self.key.is_none() => return ApiError::SignedOut.into(),
            404 | 410 if path.starts_with("/v1/builds/") => return ApiError::BuildNotFound.into(),
            429 => return ApiError::TooManyBuilds.into(),
            _ => {}
        }
        let body: Option<Value> = response.into_json().ok();
        match body.as_ref().and_then(|body| body["detail"].as_str()) {
            Some(detail) => anyhow!("{detail}"),
            None => anyhow!("The site answered with error {status}."),
        }
    }

    fn send_for_json<T: DeserializeOwned>(&self, method: &str, path: &str, body: Option<Value>) -> Result<T> {
        self.send(method, path, body)?.into_json().context("The site's answer could not be read.")
    }

    /// The oldest app version the site still accepts, if it set one.
    pub fn minimum_version(&self) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Release {
            min_version: Option<String>,
        }
        let release: Release = self.send_for_json("GET", "/v1/desktop/release", None)?;
        Ok(release.min_version)
    }

    /// Trades the code from a browser sign-in for this PC's own key.
    pub fn exchange_code(&self, code: &str, verifier: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Device {
            token: String,
        }
        let body = json!({ "code": code, "codeVerifier": verifier });
        let device: Device = self.send_for_json("POST", "/v1/devices/exchange", Some(body))?;
        Ok(device.token)
    }

    /// Ends this PC's key, so a copy of it is worthless too.
    pub fn sign_out(&self) -> Result<()> {
        self.send("DELETE", "/v1/devices/current", None).map(drop)
    }
}

impl Api for ApiClient {
    fn packs(&self) -> Result<Vec<Pack>> {
        #[derive(Deserialize)]
        struct Packs {
            packs: Vec<Pack>,
        }
        let response: Packs = self.send_for_json("GET", "/v1/desktop/packs", None)?;
        Ok(response.packs)
    }

    fn request_update(&self, request: &UpdateRequest) -> Result<UpdateResponse> {
        let body = serde_json::to_value(request)?;
        self.send_for_json("POST", "/v1/desktop/update", Some(body))
    }

    fn build(&self, job_id: &str) -> Result<Build> {
        self.send_for_json("GET", &format!("/v1/builds/{job_id}"), None)
    }

    fn download(&self, job_id: &str, to: &Path, on_progress: &dyn Fn(u8)) -> Result<String> {
        let response = self.send("GET", &format!("/v1/builds/{job_id}/result"), None)?;
        let size: Option<u64> = response.header("Content-Length").and_then(|length| length.parse().ok());
        let mut reader = response.into_reader();
        let mut file = File::create(to).context("The download could not be saved.")?;

        let mut hasher = Sha256::new();
        let mut buffer = vec![0; DOWNLOAD_BUFFER_SIZE];
        let mut received = 0;
        let mut shown_percent = 0;
        on_progress(shown_percent);
        loop {
            let count = reader.read(&mut buffer).context("The download was interrupted.")?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            file.write_all(&buffer[..count]).context("The download could not be saved.")?;
            received += count as u64;
            let percent = size.map_or(0, |size| (received * 100 / size.max(1)).min(100) as u8);
            if percent != shown_percent {
                shown_percent = percent;
                on_progress(percent);
            }
        }
        file.sync_all().context("The download could not be saved.")?;
        ensure!(size.is_none_or(|size| size == received), "The download was interrupted.");
        Ok(format!("{:x}", hasher.finalize()))
    }
}

/// Only a test server on the same PC may be reached without encryption.
fn is_on_this_pc(url: &str) -> bool {
    let host = url.strip_prefix("http://").and_then(|rest| rest.split(['/', ':']).next());
    host.is_some_and(|host| host == "127.0.0.1" || host == "localhost" || host.ends_with(".localhost"))
}

pub fn sha256_of_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn is_older_version(version: &str, than: &str) -> bool {
    let parse = |version: &str| {
        let mut numbers = version.split('.').map(|part| part.parse().unwrap_or(0));
        [(); 3].map(|()| numbers.next().unwrap_or(0u32))
    };
    parse(version) < parse(than)
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::steam::fixture::WORKSHOP_ID;

    /// Answers one request and returns it. `length` is what the answer claims to hold.
    fn serve(status: &str, length: usize, body: &'static str) -> (ApiClient, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let head = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\n\r\n");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0; 4096];
            let length = stream.read(&mut request).unwrap();
            stream.write_all((head + body).as_bytes()).unwrap();
            String::from_utf8_lossy(&request[..length]).into_owned()
        });
        (ApiClient::new(&url, Some("key".into())), server)
    }

    #[test]
    fn compares_versions_as_numbers() {
        assert!(is_older_version("0.9.1", "0.10.0"));
        assert!(!is_older_version("0.10.0", "0.9.1"));
        assert!(!is_older_version("0.2.0", "0.2.0"));
        assert!(!is_older_version("1.0", "1.0.0"));
    }

    #[test]
    fn the_request_uses_the_sites_names() {
        let steam_release = 1_798_695_634;
        let request = UpdateRequest {
            workshop_id: WORKSHOP_ID,
            check_only: true,
            steam_release: Some(steam_release),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({
                "workshopId": WORKSHOP_ID, "jobId": null, "sha256": null, "recipe": null,
                "missing": false, "check": true, "steamUpdatedAt": steam_release
            })
        );
    }

    #[test]
    fn reads_answers_and_statuses_it_does_not_know() {
        let status = |text: &str| serde_json::from_value::<UpdateStatus>(json!(text)).unwrap();
        assert_eq!(status("current"), UpdateStatus::Current);
        assert_eq!(status("needs_editor"), UpdateStatus::NeedsEditor);
        assert_eq!(status("something_new"), UpdateStatus::NeedsEditor);

        let (client, server) = serve("200 OK", 35, "{\"status\":\"running\",\"progress\":4.5}");
        let build = client.build("abc").unwrap();
        assert_eq!((build.status, build.progress), (BuildStatus::InProgress, 4.5));
        let request = server.join().unwrap();
        assert!(request.starts_with("GET /v1/builds/abc HTTP/1.1"));
        assert!(request.contains("Authorization: Bearer key"));
    }

    #[test]
    fn tells_apart_the_errors_the_app_reacts_to() {
        let (client, _) = serve("401 Unauthorized", 0, "");
        let error = client.packs().unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&ApiError::SignedOut));

        let (client, _) = serve("410 Gone", 0, "");
        let error = client.build("abc").unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&ApiError::BuildNotFound));

        let (client, _) = serve("429 Too Many Requests", 0, "");
        let error = client.packs().unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&ApiError::TooManyBuilds));

        let (client, _) = serve("503 Paused", 20, "{\"detail\":\"Paused.\"}");
        assert_eq!(client.packs().unwrap_err().to_string(), "Paused.");
    }

    #[test]
    fn nothing_leaves_the_pc_unencrypted() {
        assert!(is_on_this_pc("http://127.0.0.1:8080/"));
        assert!(is_on_this_pc("http://api.localhost:8080"));
        assert!(!is_on_this_pc("https://localhost"));
        assert!(!is_on_this_pc("http://localhost.example.com"));
        assert!(!is_on_this_pc("http://localhost@example.com"));
        assert!(ApiClient::new("http://example.com", Some("key".into())).packs().is_err());
    }

    #[test]
    fn the_key_does_not_follow_a_redirect() {
        let storage = TcpListener::bind("127.0.0.1:0").unwrap();
        let location = format!("http://{}/file", storage.local_addr().unwrap());
        let site = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = ApiClient::new(&format!("http://{}", site.local_addr().unwrap()), Some("key".into()));
        let answer = |listener: TcpListener, answer: String| {
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = vec![0; 4096];
                let length = stream.read(&mut request).unwrap();
                stream.write_all(answer.as_bytes()).unwrap();
                String::from_utf8_lossy(&request[..length]).into_owned()
            })
        };
        let site =
            answer(site, format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"));
        let storage = answer(storage, "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".into());

        let temp = tempfile::tempdir().unwrap();
        client.download("abc", &temp.path().join("download"), &|_| {}).unwrap();
        assert!(site.join().unwrap().contains("Bearer key"));
        assert!(!storage.join().unwrap().to_lowercase().contains("authorization"));
    }

    #[test]
    fn a_cut_off_download_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("download");
        let (client, _) = serve("200 OK", 3, "abc");
        let sha256 = client.download("abc", &path, &|_| {}).unwrap();
        assert_eq!(sha256, sha256_of_file(&path).unwrap());

        let (client, _) = serve("200 OK", 9, "abc");
        assert!(client.download("abc", &path, &|_| {}).is_err());
    }
}
