//! Signs in through the browser, which hands a one-time code to a local port opened for it.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::api::ApiClient;
use crate::windows;

const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(180);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_REQUEST_LINE: u64 = 8 * 1024;
const URL_SAFE_CHARACTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Waits for the player to finish in the browser and returns this PC's key.
pub fn sign_in(api_url: &str, site_url: &str) -> Result<String> {
    let listener = CallbackListener::start()?;
    windows::open_in_browser(&listener.authorize_url(site_url))?;
    let code = listener.wait_for_code(SIGN_IN_TIMEOUT)?;
    ApiClient::new(api_url, None).exchange_code(&code)
}

struct CallbackListener {
    listener: TcpListener,
    port: u16,
    /// Only a callback that repeats this belongs to our own request.
    state: String,
}

impl CallbackListener {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("A local port for the sign-in could not be opened.")?;
        listener.set_nonblocking(true)?;
        Ok(Self { port: listener.local_addr()?.port(), listener, state: random_state()? })
    }

    fn authorize_url(&self, site_url: &str) -> String {
        format!(
            "{}/desktop/authorize?port={}&state={}",
            site_url.trim_end_matches('/'),
            self.port,
            self.state
        )
    }

    fn wait_for_code(&self, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match self.listener.accept() {
                // Browsers also open connections of their own, so only the right callback ends the wait.
                Ok((stream, _)) => {
                    if let Ok(Some(code)) = self.receive_code(stream) {
                        return Ok(code);
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(POLL_INTERVAL);
                }
                Err(error) => bail!("The sign-in failed ({error})."),
            }
        }
        bail!("The sign-in took too long. Try again.")
    }

    fn receive_code(&self, mut stream: TcpStream) -> Result<Option<String>> {
        // Windows passes the listener's non-blocking mode on to its connections.
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
        stream.set_write_timeout(Some(CONNECTION_TIMEOUT))?;

        let mut request_line = String::new();
        BufReader::new(&stream).take(MAX_REQUEST_LINE).read_line(&mut request_line)?;
        let code = self.code_from_request(&request_line);
        let (status, title, text) = if code.is_some() {
            ("200 OK", "Signed in", "You can close this tab and go back to the app.")
        } else {
            ("400 Bad Request", "Sign-in failed", "Start again from the app's menu.")
        };
        // The code counts even if the browser is gone before it sees the page.
        let _ = stream.write_all(response(status, title, text).as_bytes());
        Ok(code)
    }

    fn code_from_request(&self, request_line: &str) -> Option<String> {
        let target = request_line.split(' ').nth(1)?;
        let query = target.strip_prefix("/callback?")?;
        let parameter = |name: &str| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .find(|(key, _)| *key == name)
                .map(|(_, value)| percent_decode(value))
        };
        if parameter("state")? != self.state {
            return None;
        }
        parameter("code").filter(|code| !code.is_empty())
    }
}

fn random_state() -> Result<String> {
    let bytes: [u8; 24] = windows::random_bytes()?;
    Ok(bytes.iter().map(|byte| char::from(URL_SAFE_CHARACTERS[usize::from(byte % 64)])).collect())
}

fn percent_decode(text: &str) -> String {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let escaped = match after {
            [high, low, ..] if *first == b'%' => hex_digit(*high).zip(hex_digit(*low)),
            _ => None,
        };
        decoded.push(escaped.map_or(*first, |(high, low)| high * 16 + low));
        rest = if escaped.is_some() { &after[2..] } else { after };
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_digit(character: u8) -> Option<u8> {
    char::from(character).to_digit(16).map(|digit| digit as u8)
}

fn response(status: &str, title: &str, text: &str) -> String {
    let page = format!(
        r#"<!doctype html><meta charset="utf-8"><title>{title}</title>
<body style="font:15px system-ui;background:#0b0d12;color:#e6e8ee;display:grid;place-content:center;height:100vh;margin:0;text-align:center">
<h1 style="font-size:1.25rem;margin:0 0 .5rem">{title}</h1><p style="color:#9aa1b1;margin:0">{text}</p>"#
    );
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    fn send(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // A slow browser must not be mistaken for an empty request.
        thread::sleep(Duration::from_millis(300));
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }

    #[test]
    fn only_the_right_callback_ends_the_wait() {
        let listener = CallbackListener::start().unwrap();
        let (port, state) = (listener.port, listener.state.clone());
        let browser = thread::spawn(move || {
            drop(TcpStream::connect(("127.0.0.1", port)).unwrap());
            let other = send(port, "GET /favicon.ico HTTP/1.1\r\n\r\n");
            let wrong = send(port, "GET /callback?state=wrong&code=abc HTTP/1.1\r\n\r\n");
            let request = format!("GET /callback?state={state}&code=co%2Bde%2F1 HTTP/1.1\r\n\r\n");
            (other, wrong, send(port, &request))
        });
        assert_eq!(listener.wait_for_code(TEST_TIMEOUT).unwrap(), "co+de/1");
        let (other, wrong, right) = browser.join().unwrap();
        assert!(other.contains("Sign-in failed"));
        assert!(wrong.contains("Sign-in failed"));
        assert!(right.contains("Signed in"));
    }

    #[test]
    fn stops_waiting_after_the_timeout() {
        let listener = CallbackListener::start().unwrap();
        assert!(listener.wait_for_code(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn the_link_carries_the_port_and_a_new_state() {
        let listener = CallbackListener::start().unwrap();
        let expected =
            format!("https://example.com/desktop/authorize?port={}&state={}", listener.port, listener.state);
        assert_eq!(listener.authorize_url("https://example.com/"), expected);
        assert_eq!(listener.state.len(), 24);
        assert_ne!(listener.state, random_state().unwrap());
    }

    #[test]
    fn decodes_escapes_and_leaves_bad_ones() {
        assert_eq!(percent_decode("ab%2Bcd%2Fef%3D"), "ab+cd/ef=");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        assert_eq!(percent_decode("b%C3%BCé"), "büé");
    }
}
