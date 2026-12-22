use std::collections::HashMap;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use reqwest::{
    header::{AUTHORIZATION, CONTENT_TYPE},
    Client, StatusCode, Url,
};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::Value;
use tracing::warn;

use crate::beam::beam_result;
use crate::config::CONFIG;
use crate::util::base64_decode;
use crate::{BeamResult, BeamTask};

const TIMEOUT: Duration = Duration::from_secs(30);
const REDIRECTED: &str =
    "The store redirects to another address. Set ENDPOINT_URL to the final address.";

struct Store<'a> {
    client: &'a Client,
    url: &'a Url,
    auth_header: Option<&'a str>,
    timeout: Duration,
}

/// `message` goes into the failed task, `detail` only into the log.
struct Failure {
    message: String,
    detail: String,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Counts {
    totals: HashMap<String, u64>,
    stratifiers: HashMap<String, HashMap<String, u64>>,
}

pub async fn run(task: &BeamTask) -> BeamResult {
    let from = CONFIG.beam_app_id_long.clone();
    let to = vec![task.from.clone()];
    let store = Store {
        client: &CONFIG.client,
        url: &CONFIG.endpoint_url,
        auth_header: CONFIG.auth_header.as_deref(),
        timeout: TIMEOUT,
    };
    match answer(&task.body, &store).await {
        Ok(counts) => beam_result::succeeded(from, to, task.id, BASE64.encode(counts)),
        Err(Failure { message, detail }) => {
            warn!("Failed to answer AST query: {message:?} {detail}");
            beam_result::perm_failed(from, to, task.id, message)
        }
    }
}

async fn answer(body: &str, store: &Store<'_>) -> Result<Vec<u8>, Failure> {
    let question = read_question(body)?;
    let failed = |e: reqwest::Error| {
        let message = if e.is_timeout() {
            format!("The store did not answer within {:?}.", store.timeout)
        } else if e.is_redirect() {
            REDIRECTED.into()
        } else {
            "Focus cannot reach the store.".into()
        };
        fail(message, format!("{e:?}"))
    };

    let mut request = store
        .client
        .post(store.url.clone())
        .timeout(store.timeout)
        .header(CONTENT_TYPE, "application/json")
        .body(question);
    if let Some(value) = store.auth_header.filter(|value| !value.is_empty()) {
        request = request.header(AUTHORIZATION, value);
    }
    let request = request.build().map_err(failed)?;
    let url = request.url().clone();
    let response = store.client.execute(request).await.map_err(failed)?;

    // A redirect can drop the sign-in, and the store would then count as for an anonymous caller
    if response.url() != &url {
        return Err(fail(REDIRECTED, format!("to {}", response.url())));
    }
    let status = response.status();
    let body = response.bytes().await.map_err(failed)?;
    if status.is_client_error() {
        let reason = String::from_utf8_lossy(&body);
        return Err(fail(format!("The store answered {status}: {reason}"), ""));
    }
    if status != StatusCode::OK {
        return Err(fail(
            format!("The store answered {status}."),
            format!("{:?}", String::from_utf8_lossy(&body)),
        ));
    }
    serde_json::from_slice::<Counts>(&body).map_err(|e| {
        fail(
            "The store's answer is not counts in `totals` and `stratifiers`.",
            e.to_string(),
        )
    })?;
    Ok(body.into())
}

fn fail(message: impl Into<String>, detail: impl Into<String>) -> Failure {
    Failure {
        message: message.into(),
        detail: detail.into(),
    }
}

fn read_question(body: &str) -> Result<Vec<u8>, Failure> {
    let unreadable = |reason: String| fail("Cannot parse query.", reason);
    let decode = |text: &str| base64_decode(text).map_err(|e| unreadable(e.to_string()));
    let query: Value =
        serde_json::from_slice(&decode(body)?).map_err(|e| unreadable(e.to_string()))?;
    let field = |name: &str| {
        query[name]
            .as_str()
            .ok_or_else(|| unreadable(format!("no text in `{name}`")))
    };

    if field("lang")? != "ast" {
        return Err(fail("This site answers only `ast` queries.", ""));
    }
    let question = decode(field("payload")?)?;
    serde_json::from_slice::<IgnoredAny>(&question).map_err(|e| unreadable(e.to_string()))?;
    Ok(question)
}

#[cfg(test)]
mod test {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{channel, Receiver};

    // As the Sample Locator posts it with Lens 0.6.15, where a group also has a `key`
    const QUESTION: &str = r#"{"ast":{"operand":"OR","children":[{"operand":"AND","children":[{"key":"diagnosis","operand":"OR","children":[{"key":"diagnosis","type":"EQUALS","value":"G30.1"}]}]}]},"id":"ce21fa51-ea16-44d3-8522-ac37a29c3bcb"}"#;
    const ANSWER: &str = r#"{ "totals": {"patient": 23, "specimen": 38}, "stratifiers": {"gender": {"male": 12}}, "extra": [1.50] }"#;
    const SECRET: &str = "Bearer s3cret";

    fn encode(query: &str) -> String {
        BASE64.encode(query)
    }

    fn from_page() -> String {
        encode(&format!(
            r#"{{"lang":"ast","payload":"{}"}}"#,
            encode(QUESTION)
        ))
    }

    fn http(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn stand_in(response: String, delay_before_body: Duration) -> (Url, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/data/api/lens", listener.local_addr().unwrap());
        let (sender, requests) = channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = String::new();
                let mut buffer = [0; 4096];
                while !request.contains("\r\n\r\n") || !request.ends_with('}') {
                    match stream.read(&mut buffer).unwrap() {
                        0 => break,
                        n => request.push_str(std::str::from_utf8(&buffer[..n]).unwrap()),
                    }
                }
                let _ = sender.send(request);
                let (head, body) = response.split_once("\r\n\r\n").unwrap();
                let _ = write!(stream, "{head}\r\n\r\n");
                std::thread::sleep(delay_before_body);
                let _ = stream.write_all(body.as_bytes());
            }
        });
        (Url::parse(&url).unwrap(), requests)
    }

    async fn ask(body: &str, url: &Url, auth_header: Option<&str>) -> Result<Vec<u8>, Failure> {
        let store = Store {
            client: &Client::builder().no_proxy().build().unwrap(),
            url,
            auth_header,
            timeout: Duration::from_millis(500),
        };
        answer(body, &store).await
    }

    #[tokio::test]
    async fn passes_the_question_and_the_answer_on_unchanged() {
        let (url, requests) = stand_in(http("200 OK", ANSWER), Duration::ZERO);
        for auth_header in [Some(SECRET), Some(""), None] {
            let answer = ask(&from_page(), &url, auth_header).await;
            let answer = answer.unwrap_or_else(|failure| panic!("{}", failure.message));
            assert_eq!(std::str::from_utf8(&answer), Ok(ANSWER));

            let request = requests.recv().unwrap();
            let (head, question) = request.split_once("\r\n\r\n").unwrap();
            assert_eq!(question, QUESTION);
            assert!(head.starts_with("POST /data/api/lens HTTP/1.1\r\n"));
            assert!(head.contains("content-type: application/json"));
            assert_eq!(
                head.lines()
                    .find_map(|line| line.strip_prefix("authorization: ")),
                auth_header.filter(|value| !value.is_empty())
            );
        }
    }

    #[tokio::test]
    async fn says_why_there_is_no_count() {
        let unreadable = [
            "not base64".to_string(),
            encode("not JSON"),
            encode(&format!(r#"{{"payload":"{}"}}"#, encode(QUESTION))),
            encode(r#"{"lang":"ast"}"#),
            encode(r#"{"lang":"ast","payload":"not base64"}"#),
            encode(&format!(
                r#"{{"lang":"ast","payload":"{}"}}"#,
                encode("not JSON")
            )),
        ]
        .map(|body| (body, http("200 OK", ANSWER), 0, "Cannot parse query."));

        let (elsewhere, _requests) = stand_in(http("200 OK", ANSWER), Duration::ZERO);
        let redirect = http("307 Temporary Redirect", "").replace(
            "Content-Length",
            &format!("Location: {elsewhere}\r\nContent-Length"),
        );
        let bad_form = "The store's answer is not counts in `totals` and `stratifiers`.";
        let asked = [
            (
                http("400 Bad Request", "key `weight` is unknown"),
                "The store answered 400 Bad Request: key `weight` is unknown",
            ),
            (
                http("502 Bad Gateway", "internal"),
                "The store answered 502 Bad Gateway.",
            ),
            (
                http("204 No Content", ""),
                "The store answered 204 No Content.",
            ),
            (
                redirect,
                "The store redirects to another address. Set ENDPOINT_URL to the final address.",
            ),
            (http("200 OK", "<html>Sign in</html>"), bad_form),
            (http("200 OK", r#"{"totals":{"patient":1}}"#), bad_form),
            (http("200 OK", r#"{"stratifiers":{}}"#), bad_form),
            (
                http("200 OK", r#"{"totals":{"patient":-1},"stratifiers":{}}"#),
                bad_form,
            ),
            (
                http(
                    "200 OK",
                    r#"{"totals":{},"stratifiers":{"gender":{"male":"12"}}}"#,
                ),
                bad_form,
            ),
        ]
        .map(|(response, message)| (from_page(), response, 1, message));

        let cql = (
            encode(r#"{"lang":"cql","lib":{},"measure":{}}"#),
            http("200 OK", ANSWER),
            0,
            "This site answers only `ast` queries.",
        );

        for (body, response, asked, message) in unreadable.into_iter().chain(asked).chain([cql]) {
            let (url, requests) = stand_in(response, Duration::ZERO);
            let failure = ask(&body, &url, Some(SECRET)).await.err();
            let failure = failure.unwrap_or_else(|| panic!("a count instead of: {message}"));
            assert_eq!(failure.message, message);
            assert!(!failure.detail.contains(SECRET), "{}", failure.detail);
            assert_eq!(
                requests.try_iter().count(),
                asked,
                "requests for: {message}"
            );
        }
    }

    #[tokio::test]
    async fn says_that_the_store_is_slow_or_cannot_be_reached() {
        let (slow, requests) = stand_in(http("200 OK", ANSWER), Duration::from_secs(2));
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
        let closed = Url::parse(&format!("http://{}/", closed.unwrap())).unwrap();
        for (url, message) in [
            (&slow, "The store did not answer within 500ms."),
            (&closed, "Focus cannot reach the store."),
        ] {
            let failure = ask(&from_page(), url, Some(SECRET)).await.err().unwrap();
            assert_eq!(failure.message, message);
            assert!(!failure.detail.contains(SECRET), "{}", failure.detail);
        }
        assert_eq!(requests.try_iter().count(), 1);
    }
}
