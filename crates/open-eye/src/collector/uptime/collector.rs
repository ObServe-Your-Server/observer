use chrono::{DateTime, Utc};
use reqwest::redirect::Policy;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct CheckOutcome {
    pub up: bool,
    pub latency_ms: Option<u32>,
    pub status_code: Option<u16>,
    pub message: String,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct HttpProbe {
    pub url: String,
    pub method: reqwest::Method,
    pub accepted_status_codes: Vec<(u16, u16)>,
    pub keyword: Option<String>,
    pub invert_keyword: bool,
    pub ignore_tls_errors: bool,
    pub max_redirects: u32,
}

impl CheckOutcome {
    fn down(message: String, checked_at: DateTime<Utc>) -> Self {
        CheckOutcome {
            up: false,
            latency_ms: None,
            status_code: None,
            message,
            checked_at,
        }
    }
}

pub async fn check_http(probe: &HttpProbe, timeout: Duration) -> CheckOutcome {
    let checked_at = Utc::now();
    let redirect = match probe.max_redirects {
        0 => Policy::none(),
        n => Policy::limited(n as usize),
    };
    let client = match reqwest::Client::builder()
        .timeout(timeout)
        .redirect(redirect)
        .danger_accept_invalid_certs(probe.ignore_tls_errors)
        .build()
    {
        Ok(client) => client,
        Err(e) => return CheckOutcome::down(format!("HTTP client setup failed: {e}"), checked_at),
    };

    let start = Instant::now();
    let response = match client
        .request(probe.method.clone(), &probe.url)
        .send()
        .await
    {
        Ok(response) => response,
        Err(e) => return CheckOutcome::down(format!("HTTP check failed: {e}"), checked_at),
    };
    let latency_ms = Some(start.elapsed().as_millis() as u32);
    let status_code = response.status().as_u16();

    let status_accepted = probe
        .accepted_status_codes
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&status_code));
    if !status_accepted {
        return CheckOutcome {
            up: false,
            latency_ms,
            status_code: Some(status_code),
            message: format!("HTTP status code {status_code} not accepted"),
            checked_at,
        };
    }

    let Some(keyword) = &probe.keyword else {
        return CheckOutcome {
            up: true,
            latency_ms,
            status_code: Some(status_code),
            message: format!("HTTP check successful with status code {status_code}"),
            checked_at,
        };
    };

    let (up, message) = match response.text().await {
        Ok(body) => match (body.contains(keyword.as_str()), probe.invert_keyword) {
            (true, false) => (true, format!("Keyword '{keyword}' found")),
            (false, false) => (false, format!("Keyword '{keyword}' not found")),
            (true, true) => (
                false,
                format!("Keyword '{keyword}' found but must be absent"),
            ),
            (false, true) => (true, format!("Keyword '{keyword}' absent")),
        },
        Err(e) => (false, format!("Reading HTTP response body failed: {e}")),
    };
    CheckOutcome {
        up,
        latency_ms,
        status_code: Some(status_code),
        message,
        checked_at,
    }
}

pub async fn check_tcp(host: &str, port: u16, timeout: Duration) -> CheckOutcome {
    let checked_at = Utc::now();
    let start = Instant::now();
    let addr = format!("{host}:{port}");
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(&addr)).await {
        Ok(Ok(_stream)) => CheckOutcome {
            up: true,
            latency_ms: Some(start.elapsed().as_millis() as u32),
            status_code: None,
            message: format!("TCP check successful to {addr}"),
            checked_at,
        },
        Ok(Err(e)) => CheckOutcome::down(format!("TCP check failed to {addr}: {e}"), checked_at),
        Err(_) => CheckOutcome::down(
            format!("TCP check to {addr} timed out after {timeout:?}"),
            checked_at,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TIMEOUT: Duration = Duration::from_secs(2);

    async fn serve_once(status_line: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{addr}/")
    }

    fn probe(url: String) -> HttpProbe {
        HttpProbe {
            url,
            method: reqwest::Method::GET,
            accepted_status_codes: vec![(200, 299)],
            keyword: None,
            invert_keyword: false,
            ignore_tls_errors: false,
            max_redirects: 10,
        }
    }

    #[tokio::test]
    async fn tcp_up() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(check_tcp("127.0.0.1", port, TIMEOUT).await.up);
    }

    #[tokio::test]
    async fn tcp_down() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert!(!check_tcp("127.0.0.1", port, TIMEOUT).await.up);
    }

    #[tokio::test]
    async fn http_accepted_status() {
        let url = serve_once("200 OK", "hello").await;
        let outcome = check_http(&probe(url), TIMEOUT).await;
        assert!(outcome.up);
        assert_eq!(outcome.status_code, Some(200));
    }

    #[tokio::test]
    async fn http_rejected_status() {
        let url = serve_once("503 Service Unavailable", "").await;
        let outcome = check_http(&probe(url), TIMEOUT).await;
        assert!(!outcome.up);
        assert_eq!(outcome.status_code, Some(503));
    }

    #[tokio::test]
    async fn http_custom_accepted_range() {
        let url = serve_once("404 Not Found", "").await;
        let mut p = probe(url);
        p.accepted_status_codes = vec![(200, 299), (404, 404)];
        assert!(check_http(&p, TIMEOUT).await.up);
    }

    #[tokio::test]
    async fn http_keyword() {
        let cases = [
            ("hello ObServe", false, true),
            ("hello world", false, false),
            ("hello ObServe", true, false),
            ("hello world", true, true),
        ];
        for (body, invert, expected_up) in cases {
            let mut p = probe(serve_once("200 OK", body).await);
            p.keyword = Some("ObServe".into());
            p.invert_keyword = invert;
            assert_eq!(
                check_http(&p, TIMEOUT).await.up,
                expected_up,
                "body={body:?} invert={invert}"
            );
        }
    }

    #[tokio::test]
    async fn http_redirect_not_followed_with_zero_max_redirects() {
        let url = serve_once("302 Found\r\nLocation: http://127.0.0.1:1/", "").await;
        let mut p = probe(url);
        p.max_redirects = 0;
        let outcome = check_http(&p, TIMEOUT).await;
        assert!(!outcome.up);
        assert_eq!(outcome.status_code, Some(302));
    }
}
