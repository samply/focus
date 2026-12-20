use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use reqwest::{header::AUTHORIZATION, Client, StatusCode, Url};
use serde_json::json;
use tokio::sync::Mutex;
use tracing::warn;

use crate::ast::{Ast, Child, Condition, ConditionType, ConditionValue, Operand, Operation};
use crate::beam::beam_result;
use crate::blaze::{parse_blaze_query_payload_ast, Language};
use crate::config::CONFIG;
use crate::lensql::Error;
use crate::util::base64_decode;
use crate::{BeamResult, BeamTask};

const TIMEOUT: Duration = Duration::from_secs(30);

// MOLGENIS EMX2 can fail when one account sends several questions at once
static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());

struct Beacon<'a> {
    client: &'a Client,
    url: &'a Url,
    auth_header: Option<&'a str>,
    timeout: Duration,
}

type Params = Vec<(&'static str, String)>;

pub async fn run(task: &BeamTask) -> BeamResult {
    let from = CONFIG.beam_app_id_long.clone();
    let to = vec![task.from.clone()];
    let beacon = Beacon {
        client: &CONFIG.client,
        url: &CONFIG.endpoint_url,
        auth_header: CONFIG.auth_header.as_deref(),
        timeout: TIMEOUT,
    };
    match answer(&task.body, &beacon).await {
        Ok(body) => beam_result::succeeded(from, to, task.id, BASE64.encode(body)),
        Err(Error::Rejected(message)) => {
            warn!("Rejected query for Beacon: {message:?}");
            beam_result::perm_failed(from, to, task.id, message)
        }
        Err(Error::Failed(message)) => {
            warn!("Failed to query Beacon: {message}");
            beam_result::perm_failed(from, to, task.id, "Failed to execute query.".into())
        }
    }
}

async fn answer(body: &str, beacon: &Beacon<'_>) -> Result<String, Error> {
    let ast = parse(body).ok_or_else(|| Error::Rejected("Cannot parse query.".into()))?;
    let params = translate(&ast.ast)?;
    let count = count_individuals(beacon, &params).await?;
    if params.is_empty() && count == 0 {
        return Err(Error::Failed(
            "0 people in total, so the store is empty or the account has too few rights".into(),
        ));
    }
    Ok(json!({"totals": {"patient": count}, "stratifiers": {}}).to_string())
}

fn parse(body: &str) -> Option<Ast> {
    match serde_json::from_slice(&base64_decode(body).ok()?).ok()? {
        Language::Ast(query) => parse_blaze_query_payload_ast(&query.payload).ok(),
        Language::Cql(_) => None,
    }
}

async fn count_individuals(beacon: &Beacon<'_>, params: &Params) -> Result<u64, Error> {
    let failed = |e: reqwest::Error| Error::Failed(e.to_string());
    let address = format!("{}/individuals", beacon.url.as_str().trim_end_matches('/'));
    let mut url = Url::parse(&address).map_err(|e| Error::Failed(format!("{address}: {e}")))?;
    url.query_pairs_mut()
        .append_pair("requestedGranularity", "count")
        .extend_pairs(params);
    let mut request = beacon.client.get(url.clone()).timeout(beacon.timeout);
    if let Some(value) = beacon.auth_header {
        request = request.header(AUTHORIZATION, value);
    }

    let _turn = ONE_AT_A_TIME.lock().await;
    let response = request.send().await.map_err(failed)?;
    // A redirect to another host loses the sign-in, and an anonymous caller can get a 0
    if response.url() != &url {
        return Err(Error::Failed(format!(
            "it redirected to {}, so set ENDPOINT_URL to the final address",
            response.url()
        )));
    }
    if response.status() != StatusCode::OK {
        return Err(Error::Failed(format!("it answered {}", response.status())));
    }
    let answer: serde_json::Value = response.json().await.map_err(failed)?;
    answer["responseSummary"]["numTotalResults"]
        .as_u64()
        .ok_or_else(|| Error::Failed("no count in responseSummary.numTotalResults".into()))
}

fn translate(tree: &Operation) -> Result<Params, Error> {
    let mut variant = None;
    let mut diagnoses = Vec::new();
    for condition in required_conditions(tree)? {
        let key = condition.key.as_str();
        let reject = |reason: String| Err(Error::Rejected(format!("{key}: {reason}")));
        let (ConditionType::Equals, ConditionValue::String(value)) =
            (&condition.type_, &condition.value)
        else {
            return reject("only EQUALS with one text value is supported".into());
        };
        match key {
            "genomic_variant" => {
                let Some(params) = variant_params(value) else {
                    return reject(format!(
                        "`{value}` is not a variant like chr19:44908684:T:C"
                    ));
                };
                if variant.replace(params).is_some() {
                    return reject("only one variant per query is supported".into());
                }
            }
            "diagnosis" if is_icd10(value) => diagnoses.push(format!("ICD10:{value}")),
            "diagnosis" => return reject(format!("`{value}` is not an ICD-10 code like G30.1")),
            _ => return reject("not supported".into()),
        }
    }
    let mut params = variant.unwrap_or_default();
    if !diagnoses.is_empty() {
        params.push(("filters", diagnoses.join(",")));
    }
    Ok(params)
}

fn required_conditions(tree: &Operation) -> Result<Vec<&Condition>, Error> {
    let conditions = all_conditions(tree);
    if conditions.is_empty() {
        return Ok(conditions);
    }
    without_or(tree).ok_or_else(|| {
        let mut keys: Vec<&str> = conditions.iter().map(|c| c.key.as_str()).collect();
        keys.dedup();
        Error::Rejected(format!("{}: OR is not supported", keys.join(", ")))
    })
}

fn without_or(tree: &Operation) -> Option<Vec<&Condition>> {
    if tree.operand == Operand::Or && tree.children.len() != 1 {
        return Some(vec![diagnosis_with_subcodes(&tree.children)?]);
    }
    let mut conditions = Vec::new();
    for child in &tree.children {
        match child {
            Child::Condition(condition) => conditions.push(condition),
            Child::Operation(operation) => conditions.extend(without_or(operation)?),
        }
    }
    Some(conditions)
}

/// The diagnosis of which all others are subcodes. Beacon counts the subcodes of a code too.
fn diagnosis_with_subcodes(choices: &[Child]) -> Option<&Condition> {
    let mut codes = Vec::new();
    for choice in choices {
        match choice {
            Child::Condition(
                condition @ Condition {
                    key,
                    type_: ConditionType::Equals,
                    value: ConditionValue::String(code),
                },
            ) if key == "diagnosis" && is_icd10(code) => codes.push((condition, code)),
            _ => return None,
        }
    }
    codes
        .iter()
        .find(|(_, parent)| {
            codes
                .iter()
                .all(|(_, code)| code.split('.').next() == Some(parent.as_str()))
        })
        .map(|(condition, _)| *condition)
}

fn all_conditions(tree: &Operation) -> Vec<&Condition> {
    tree.children
        .iter()
        .flat_map(|child| match child {
            Child::Condition(condition) => vec![condition],
            Child::Operation(operation) => all_conditions(operation),
        })
        .collect()
}

/// Reads chromosome:position:ref:alt. A VCF file counts positions from 1, Beacon from 0.
fn variant_params(value: &str) -> Option<Params> {
    let [chromosome, position, reference, alternate] = value
        .trim()
        .split(':')
        .collect::<Vec<_>>()
        .try_into()
        .ok()?;
    let name = chromosome.strip_prefix("chr").unwrap_or(chromosome);
    let is_chromosome =
        matches!(name, "X" | "Y" | "M" | "MT") || (1..=22).any(|n: u8| n.to_string() == name);
    let is_number = position.bytes().all(|b| b.is_ascii_digit());
    let reference = reference.to_ascii_uppercase();
    let alternate = alternate.to_ascii_uppercase();
    let are_bases = |s: &str| !s.is_empty() && s.bytes().all(|b| b"ACGT".contains(&b));
    if !(is_chromosome && is_number && are_bases(&reference) && are_bases(&alternate)) {
        return None;
    }
    let start = position.parse::<u64>().ok()?.checked_sub(1)?;
    Some(vec![
        ("assemblyId", "GRCh38".into()),
        ("referenceName", chromosome.into()),
        ("start", start.to_string()),
        ("referenceBases", reference),
        ("alternateBases", alternate),
    ])
}

fn is_icd10(code: &str) -> bool {
    let is_part = |b: &u8| b.is_ascii_digit() || b.is_ascii_uppercase();
    let (category, detail) = code.split_once('.').unwrap_or((code, "0"));
    matches!(category.as_bytes(), [a, b, c] if a.is_ascii_uppercase() && b.is_ascii_digit() && is_part(c))
        && (1..=4).contains(&detail.len())
        && detail.as_bytes().iter().all(is_part)
}

#[cfg(test)]
mod test {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{channel, Receiver};

    // As posted by the Sample Locator with Lens 0.6.15, where a group also has a `key`
    const FROM_PAGE: &str = r#"{"ast":{"operand":"OR","children":[{"operand":"AND","children":[{"key":"genomic_variant","operand":"OR","children":[{"key":"genomic_variant","type":"EQUALS","value":"chr19:44908684:T:C"}]},{"key":"diagnosis","operand":"OR","children":[{"key":"diagnosis","type":"EQUALS","value":"G30.1"}]}]}]},"id":"ce21fa51-ea16-44d3-8522-ac37a29c3bcb"}"#;
    const EVERYONE: &str =
        r#"{"ast":{"operand":"OR","children":[]},"id":"e2ae02cf-d73f-4273-bb81-9c7fe3458774"}"#;
    const SEVEN: &str = r#"{"responseSummary":{"exists":true,"numTotalResults":7}}"#;
    const ZERO: &str = r#"{"responseSummary":{"exists":false,"numTotalResults":0}}"#;

    fn task_body(tree: &str) -> String {
        BASE64.encode(format!(
            r#"{{"lang":"ast","payload":"{}"}}"#,
            BASE64.encode(tree)
        ))
    }

    fn equals(key: &str, value: &str) -> String {
        format!(r#"{{"key":"{key}","type":"EQUALS","value":"{value}"}}"#)
    }

    fn group(operand: &str, children: &[String]) -> String {
        format!(
            r#"{{"operand":"{operand}","children":[{}]}}"#,
            children.join(",")
        )
    }

    fn params(tree: &str) -> Result<String, String> {
        match translate(&serde_json::from_str(tree).unwrap()) {
            Ok(params) => Ok(params
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("&")),
            Err(Error::Rejected(message)) => Err(message),
            Err(Error::Failed(message)) => panic!("failed: {message}"),
        }
    }

    /// Answers each connection with `response` after `delay`. Gives each request and whether another one was waiting.
    fn stand_in(response: String, delay: Duration) -> (Url, Receiver<(String, bool)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/data/api/beacon", listener.local_addr().unwrap());
        let (sender, requests) = channel();
        std::thread::spawn(move || {
            let mut waiting = None;
            loop {
                let mut stream = waiting
                    .take()
                    .unwrap_or_else(|| listener.accept().unwrap().0);
                let mut buffer = [0; 4096];
                let length = stream.read(&mut buffer).unwrap();
                std::thread::sleep(delay);
                listener.set_nonblocking(true).unwrap();
                waiting = listener.accept().ok().map(|(stream, _)| stream);
                listener.set_nonblocking(false).unwrap();
                if let Some(stream) = &waiting {
                    stream.set_nonblocking(false).unwrap();
                }
                let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
                let _ = sender.send((request, waiting.is_some()));
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (Url::parse(&url).unwrap(), requests)
    }

    fn http(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    async fn ask(
        tree: &str,
        response: String,
    ) -> (Result<String, Error>, Receiver<(String, bool)>) {
        let (url, requests) = stand_in(response, Duration::ZERO);
        let beacon = Beacon {
            client: &Client::new(),
            url: &url,
            auth_header: Some("Bearer abc"),
            timeout: Duration::from_secs(5),
        };
        (answer(&task_body(tree), &beacon).await, requests)
    }

    #[test]
    fn translates_what_beacon_can_answer_exactly() {
        let diagnosis = |code| equals("diagnosis", code);
        let variant = |value| group("AND", &[equals("genomic_variant", value)]);
        let apoe = "assemblyId=GRCh38&referenceName=chr19&start=44908683&referenceBases=T&alternateBases=C";
        for (tree, expected) in [
            (group("AND", &[]), ""),
            (group("OR", &[group("AND", &[])]), ""),
            (group("OR", &[group("AND", &[]), group("AND", &[])]), ""),
            (variant("chr19:44908684:T:C"), apoe),
            (variant(" chr19:44908684:T:C "), apoe),
            (
                variant("X:1:a:cg"),
                "assemblyId=GRCh38&referenceName=X&start=0&referenceBases=A&alternateBases=CG",
            ),
            (
                group("OR", &[diagnosis("C4A.1234")]),
                "filters=ICD10:C4A.1234",
            ),
            (
                group(
                    "AND",
                    &[diagnosis("G30.1"), group("OR", &[diagnosis("C50")])],
                ),
                "filters=ICD10:G30.1,ICD10:C50",
            ),
        ] {
            assert_eq!(params(&tree).as_deref(), Ok(expected), "{tree}");
        }
    }

    #[test]
    fn sends_one_code_for_an_or_of_a_diagnosis_and_its_own_subcodes() {
        // As posted by the Sample Locator for its suggestion `C50.%`
        let from_page = r#"{"operand":"OR","children":[{"operand":"AND","children":[{"key":"diagnosis","operand":"OR","children":[{"operand":"OR","key":"diagnosis","children":[{"key":"diagnosis","type":"EQUALS","value":"C50"},{"key":"diagnosis","type":"EQUALS","value":"C50.0"},{"key":"diagnosis","type":"EQUALS","value":"C50.1"},{"key":"diagnosis","type":"EQUALS","value":"C50.2"},{"key":"diagnosis","type":"EQUALS","value":"C50.3"},{"key":"diagnosis","type":"EQUALS","value":"C50.4"},{"key":"diagnosis","type":"EQUALS","value":"C50.5"},{"key":"diagnosis","type":"EQUALS","value":"C50.6"},{"key":"diagnosis","type":"EQUALS","value":"C50.8"},{"key":"diagnosis","type":"EQUALS","value":"C50.9"}]}]}]}]}"#;
        assert_eq!(params(from_page).as_deref(), Ok("filters=ICD10:C50"));

        let c50 = equals("diagnosis", "C50");
        let c50_1 = equals("diagnosis", "C50.1");
        for other in [
            equals("diagnosis", "C61"),
            equals("diagnosis", "C501"),
            equals("diagnosis", "C50.%"),
            equals("gender", "C50.2"),
            c50_1.replace("EQUALS", "NOT_EQUALS"),
            group("AND", std::slice::from_ref(&c50_1)),
        ] {
            let tree = group("OR", &[c50.clone(), c50_1.clone(), other]);
            params(&tree).expect_err(&tree);
        }
        for other in ["C50.0", "C50.11"] {
            let tree = group("OR", &[c50_1.clone(), equals("diagnosis", other)]);
            params(&tree).expect_err(&tree);
        }
    }

    #[test]
    fn rejects_a_question_that_beacon_cannot_answer_exactly_and_names_the_term() {
        let c50 = equals("diagnosis", "C50");
        let variant = equals("genomic_variant", "chr19:44908684:T:C");
        for (tree, term) in [
            (
                group("AND", &[variant.clone(), equals("gender", "female")]),
                "gender",
            ),
            (
                group("OR", &[c50.clone(), equals("diagnosis", "C61")]),
                "diagnosis",
            ),
            (
                group(
                    "OR",
                    &[group("AND", std::slice::from_ref(&c50)), group("AND", &[])],
                ),
                "diagnosis",
            ),
            (group("AND", &[c50.clone(), group("OR", &[])]), "diagnosis"),
            (group("AND", &[variant.clone(), variant]), "genomic_variant"),
            (
                group("AND", &[c50.replace("EQUALS", "NOT_EQUALS")]),
                "diagnosis",
            ),
            (
                group("AND", &[c50.replace(r#""C50""#, r#"["C50"]"#)]),
                "diagnosis",
            ),
        ] {
            let message = params(&tree).expect_err(&tree);
            assert!(message.contains(term), "{tree}: {message}");
        }
    }

    #[test]
    fn rejects_a_value_that_is_not_well_formed() {
        for (key, values) in [
            (
                "genomic_variant",
                &[
                    "",
                    "chr19:5:T",
                    "chr19:5:T:C:x",
                    "chr19:0:T:C",
                    "chr19:-5:T:C",
                    "chr19:+5:T:C",
                    "chr19: 5:T:C",
                    "chr19::T:C",
                    "chr19:5:N:C",
                    "chr19:5:T:",
                    "chr19:5::C",
                    "chr0:5:T:C",
                    "chr23:5:T:C",
                    "019:5:T:C",
                    "chrchr19:5:T:C",
                    "chr:5:T:C",
                    ":5:T:C",
                    "chr19:5:T:C&filters=x",
                    "chr19:99999999999999999999:T:C",
                ][..],
            ),
            (
                "diagnosis",
                &[
                    "",
                    "G",
                    "G3",
                    "G...",
                    "G30.",
                    "G30.1.",
                    "G30.12345",
                    "g30.1",
                    "G30.1-",
                    "G30.%",
                    "ICD10:G30.1",
                    "G30.1,cohort_role:case",
                    "\u{e9}30",
                ][..],
            ),
        ] {
            for value in values {
                let tree = group("AND", &[equals(key, value)]);
                let message = params(&tree).expect_err(&tree);
                assert!(message.contains(key), "{value}: {message}");
            }
        }
    }

    #[tokio::test]
    async fn rejects_a_task_that_it_cannot_read() {
        let no_type =
            r#"{"ast":{"operand":"AND","children":[{"key":"diagnosis","value":"C50"}]},"id":"x"}"#;
        for body in [
            "%".to_string(),
            BASE64.encode("{}"),
            BASE64.encode(r#"{"lang":"cql","lib":{},"measure":{}}"#),
            task_body(no_type),
        ] {
            let url = Url::parse("http://127.0.0.1:1").unwrap();
            let beacon = Beacon {
                client: &Client::new(),
                url: &url,
                auth_header: None,
                timeout: Duration::from_secs(5),
            };
            let Err(Error::Rejected(message)) = answer(&body, &beacon).await else {
                panic!("not rejected: {body}");
            };
            assert_eq!(message, "Cannot parse query.");
        }
    }

    #[tokio::test]
    async fn sends_the_question_of_the_page_and_returns_the_count() {
        let (result, requests) = ask(FROM_PAGE, http("200 OK", SEVEN)).await;
        let expected = serde_json::json!({"totals": {"patient": 7}, "stratifiers": {}});
        let result: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
        assert_eq!(result, expected);
        let (request, _) = requests.recv().unwrap();
        assert!(
            request.starts_with("GET /data/api/beacon/individuals?requestedGranularity=count&assemblyId=GRCh38&referenceName=chr19&start=44908683&referenceBases=T&alternateBases=C&filters=ICD10%3AG30.1 HTTP"),
            "{request}"
        );
        assert!(
            request.contains("authorization: Bearer abc\r\n"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn accepts_an_address_with_a_slash_at_the_end_and_no_sign_in() {
        let (url, requests) = stand_in(http("200 OK", SEVEN), Duration::ZERO);
        let beacon = Beacon {
            client: &Client::new(),
            url: &Url::parse(&format!("{url}/")).unwrap(),
            auth_header: None,
            timeout: Duration::from_secs(5),
        };
        assert!(answer(&task_body(EVERYONE), &beacon).await.is_ok());
        let (request, _) = requests.recv().unwrap();
        assert!(
            request.starts_with("GET /data/api/beacon/individuals?requestedGranularity=count HTTP"),
            "{request}"
        );
        assert!(!request.contains("authorization"), "{request}");
    }

    #[tokio::test]
    async fn a_zero_is_an_answer_only_when_the_question_has_a_condition() {
        assert!(ask(FROM_PAGE, http("200 OK", ZERO)).await.0.is_ok());
        assert!(matches!(
            ask(EVERYONE, http("200 OK", ZERO)).await.0,
            Err(Error::Failed(_))
        ));
        assert!(ask(EVERYONE, http("200 OK", SEVEN)).await.0.is_ok());
    }

    #[tokio::test]
    async fn fails_when_beacon_gives_no_proper_count() {
        for response in [
            http("500 Internal Server Error", SEVEN),
            http("400 Bad Request", SEVEN),
            http("203 Non-Authoritative Information", SEVEN),
            http("200 OK", "<html>"),
            http("200 OK", r#"{"responseSummary":{"exists":false}}"#),
            http("200 OK", r#"{"responseSummary":{"numTotalResults":null}}"#),
            http("200 OK", r#"{"responseSummary":{"numTotalResults":"7"}}"#),
            http("200 OK", r#"{"responseSummary":{"numTotalResults":7.5}}"#),
            http("200 OK", r#"{"responseSummary":{"numTotalResults":-1}}"#),
            http("200 OK", SEVEN).replace("Length: ", "Length: 9"),
        ] {
            let (result, _) = ask(FROM_PAGE, response.clone()).await;
            assert!(matches!(result, Err(Error::Failed(_))), "{response}");
        }
    }

    #[tokio::test]
    async fn fails_when_beacon_redirects_because_that_can_drop_the_sign_in() {
        let (other, _requests) = stand_in(http("200 OK", ZERO), Duration::ZERO);
        let redirect = http("307 Temporary Redirect", "").replace(
            "Content-Length",
            &format!("Location: {other}\r\nContent-Length"),
        );
        let (result, _) = ask(FROM_PAGE, redirect).await;
        assert!(matches!(result, Err(Error::Failed(_))));
    }

    #[tokio::test]
    async fn fails_when_beacon_is_too_slow() {
        let (url, _requests) = stand_in(http("200 OK", SEVEN), Duration::from_secs(2));
        let beacon = Beacon {
            client: &Client::new(),
            url: &url,
            auth_header: None,
            timeout: Duration::from_millis(100),
        };
        let result = answer(&task_body(FROM_PAGE), &beacon).await;
        assert!(matches!(result, Err(Error::Failed(_))));
    }

    #[tokio::test]
    async fn asks_one_question_at_a_time() {
        let (url, requests) = stand_in(http("200 OK", SEVEN), Duration::from_millis(200));
        let beacon = Beacon {
            client: &Client::new(),
            url: &url,
            auth_header: None,
            timeout: Duration::from_secs(5),
        };
        let body = task_body(FROM_PAGE);
        let (first, second) = tokio::join!(answer(&body, &beacon), answer(&body, &beacon));
        assert!(first.is_ok() && second.is_ok());
        let waited: Vec<bool> = requests.try_iter().map(|(_, waiting)| waiting).collect();
        assert_eq!(waited, [false, false]);
    }
}
