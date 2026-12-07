//! Grafana's alerting HTTP API, as Grafana 11.6, 12.4 and 13.3 serve it:
//! only the two requests and the fields the keys use. Every request is a
//! GET with `Authorization: Bearer <token>`, follows no redirect, gives up
//! after 8 seconds and reads at most 8 MB.
//!
//! - Firing alerts: `GET /api/alertmanager/grafana/api/v2/alerts`, the
//!   Grafana-managed Alertmanager's alerts, with `active`, `silenced` and
//!   `inhibited` and one `filter` per label matcher (permission
//!   `alert.instances:read`). The reply is a `gettableAlerts` array.
//! - Rule states: `GET /api/prometheus/grafana/api/v1/rules`, with one
//!   `rule_uid` per rule and `limit_alerts=0` (permission
//!   `alert.rules:read`). The reply is a `RuleResponse`. Grafana before
//!   12.4 ignores `rule_uid` and lists every rule, so the rules are always
//!   picked from the reply by `uid`.

use std::{collections::BTreeMap, time::Duration};

use reqwest::{
    Response, Url,
    header::{HeaderValue, LOCATION},
    redirect::Policy,
};
use serde::{Deserialize, de::DeserializeOwned};

use crate::failure::Failure;

const TIMEOUT: Duration = Duration::from_secs(8);
/// Grafana before 12.4 lists every rule whatever `rule_uid` says, each
/// with its query, so a large installation's reply runs to megabytes.
const MAX_REPLY: usize = 8 * 1024 * 1024;

const ALERTS: &str = "api/alertmanager/grafana/api/v2/alerts";
const RULES: &str = "api/prometheus/grafana/api/v1/rules";

/// `gettableAlert`: an alert is counted, so only a required field is read,
/// to tell an alert list from some other JSON array.
#[derive(Debug, Deserialize)]
struct Alert {
    #[expect(dead_code, reason = "read only to check the reply's shape")]
    fingerprint: String,
}

/// `RuleResponse`.
#[derive(Debug, Deserialize)]
struct RuleResponse {
    status: String,
    error: Option<String>,
    data: Option<RuleDiscovery>,
}

/// `RuleDiscovery`.
#[derive(Debug, Deserialize)]
struct RuleDiscovery {
    groups: Vec<RuleGroup>,
}

/// `RuleGroup`.
#[derive(Debug, Deserialize)]
struct RuleGroup {
    rules: Vec<AlertingRule>,
}

/// `AlertingRule`, with its embedded `Rule`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlertingRule {
    /// Left out (`omitempty`) by Grafana 12.4 and 13.3 only when empty.
    #[serde(default)]
    uid: String,
    name: String,
    /// `pending`, `firing`, `inactive` or `recovering`; left out when empty.
    #[serde(default)]
    state: String,
    /// `unknown`, `error`, `ok` or `nodata`.
    health: String,
    /// Not in Grafana 11.6.
    #[serde(default)]
    is_paused: bool,
}

/// One alert rule, as its key shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    pub state: State,
}

/// A rule's state: its alert state, else its health.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Normal,
    Pending,
    Recovering,
    Firing,
    NoData,
    Error,
    Paused,
    /// A state this plugin doesn't know, as Grafana wrote it.
    Other(String),
}

impl From<&AlertingRule> for State {
    /// A paused rule is not evaluated, so its state says nothing. Firing,
    /// pending and recovering come from the rule's instances; an instance
    /// in error or with no data leaves the state `inactive` and shows in
    /// the rule's health, as Grafana's own list shows it.
    fn from(rule: &AlertingRule) -> Self {
        if rule.is_paused {
            return Self::Paused;
        }
        match (rule.state.as_str(), rule.health.as_str()) {
            ("firing", _) => Self::Firing,
            ("pending", _) => Self::Pending,
            ("recovering", _) => Self::Recovering,
            ("inactive" | "", "error") => Self::Error,
            ("inactive" | "", "nodata") => Self::NoData,
            ("inactive" | "", _) => Self::Normal,
            (other, _) => Self::Other(other.to_owned()),
        }
    }
}

/// Each uid asked for, with the rule Grafana listed for it, if any.
pub type Rules = BTreeMap<String, Option<Rule>>;

/// A client for one Grafana.
#[derive(Clone)]
pub struct Grafana {
    http: reqwest::Client,
    base: Url,
}

impl Grafana {
    pub fn new(base: Url) -> Result<Self, Failure> {
        let http = reqwest::Client::builder()
            // A redirect, even to the same host, is not followed, so the
            // token never goes anywhere but `url`.
            .redirect(Policy::none())
            .connect_timeout(TIMEOUT)
            .timeout(TIMEOUT)
            .build()
            .map_err(|error| {
                Failure::Offline(format!("HTTP can't be set up: {}", chain(&error)))
            })?;
        Ok(Self { http, base })
    }

    /// How many alerts are firing, not silenced or inhibited, and matched by
    /// every one of `matchers`.
    pub async fn firing(&self, token: &HeaderValue, matchers: &[String]) -> Result<u64, Failure> {
        let mut query = vec![
            ("active", "true"),
            ("silenced", "false"),
            ("inhibited", "false"),
        ];
        query.extend(matchers.iter().map(|matcher| ("filter", matcher.as_str())));
        let alerts: Vec<Alert> = self
            .get(token, ALERTS, &query, Failure::BadMatchers)
            .await?;
        Ok(alerts.len() as u64)
    }

    /// Each of `uids`, with its rule if Grafana lists it.
    pub async fn rules(&self, token: &HeaderValue, uids: &[String]) -> Result<Rules, Failure> {
        let mut query: Vec<(&str, &str)> =
            uids.iter().map(|uid| ("rule_uid", uid.as_str())).collect();
        // Each rule's state without the list of its instances.
        query.push(("limit_alerts", "0"));
        let reply: RuleResponse = self
            .get(token, RULES, &query, |why| {
                Failure::BadReply(format!("Grafana refused the request: {why}"))
            })
            .await?;
        if reply.status != "success" {
            return Err(Failure::BadReply(format!(
                "status {}: {}",
                reply.status,
                reply.error.unwrap_or_default()
            )));
        }
        let groups = reply.data.map(|data| data.groups).unwrap_or_default();
        let mut rules: Rules = uids.iter().map(|uid| (uid.clone(), None)).collect();
        for rule in groups.iter().flat_map(|group| &group.rules) {
            if let Some(slot) = rules.get_mut(&rule.uid) {
                *slot = Some(Rule {
                    name: rule.name.clone(),
                    state: State::from(rule),
                });
            }
        }
        Ok(rules)
    }

    async fn get<T: DeserializeOwned>(
        &self,
        token: &HeaderValue,
        path: &str,
        query: &[(&str, &str)],
        bad_request: fn(String) -> Failure,
    ) -> Result<T, Failure> {
        let mut url = self
            .base
            .join(path)
            .map_err(|error| Failure::BadUrl(error.to_string()))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let response = self
            .http
            .get(url)
            .header("Authorization", token.clone())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(Failure::Moved(response.headers().get(LOCATION).map(
                |location| printable(&String::from_utf8_lossy(location.as_bytes())),
            )));
        }
        if matches!(status.as_u16(), 401 | 403) {
            return Err(Failure::Refused(status.as_u16()));
        }
        if status.as_u16() == 400 {
            let body = body(response).await?;
            return Err(bad_request(message(&body)));
        }
        if !status.is_success() {
            return Err(Failure::Status(status.as_u16()));
        }
        let body = body(response).await?;
        serde_json::from_slice(&body).map_err(|error| Failure::BadReply(error.to_string()))
    }
}

/// Grafana's alert list, of the Grafana-managed Alertmanager the firing
/// count comes from, narrowed to `matchers` (a firing key's setting as
/// written) when there are any: the page that lists the alerts a firing
/// key counts.
pub fn alerts_page(base: &Url, matchers: &str) -> Option<Url> {
    let mut url = base.join("alerting/groups").ok()?;
    url.query_pairs_mut().append_pair("alertmanager", "grafana");
    if !matchers.trim().is_empty() {
        url.query_pairs_mut()
            .append_pair("queryString", matchers.trim());
    }
    Some(url)
}

/// The page of the rule `uid`, at the address Grafana gives when a rule is
/// shared.
pub fn rule_page(base: &Url, uid: &str) -> Option<Url> {
    let mut url = base.join("alerting/grafana/").ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push(uid)
        .push("view");
    Some(url)
}

/// Grafana's error `message`, else the start of the body.
fn message(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Error {
        message: String,
    }
    match serde_json::from_slice::<Error>(body) {
        Ok(error) => error.message,
        Err(_) => String::from_utf8_lossy(body).chars().take(200).collect(),
    }
}

/// The reply's body, refused once it passes `MAX_REPLY`.
async fn body(mut response: Response) -> Result<Vec<u8>, Failure> {
    let too_big = || Failure::BadReply("it is over 8 MB".to_owned());
    if response
        .content_length()
        .is_some_and(|length| length > MAX_REPLY as u64)
    {
        return Err(too_big());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
        if body.len() + chunk.len() > MAX_REPLY {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// `text` cut to `MAX_SHOWN` characters, its control characters escaped,
/// so a header Grafana sent can't break up or forge the log's lines.
fn printable(text: &str) -> String {
    const MAX_SHOWN: usize = 200;
    let mut shown = String::new();
    for ch in text.chars().take(MAX_SHOWN) {
        if ch.is_control() {
            shown.extend(ch.escape_default());
        } else {
            shown.push(ch);
        }
    }
    if text.chars().nth(MAX_SHOWN).is_some() {
        shown.push('…');
    }
    shown
}

/// A request that got no reply. The detail leaves out the URL, so one
/// outage reads the same for every request and is logged once.
fn unreachable(error: reqwest::Error) -> Failure {
    let error = error.without_url();
    match refused_certificate(&error) {
        Some(why) => Failure::BadCert(why.to_string()),
        None => Failure::Offline(chain(&error)),
    }
}

/// The reason rustls refused the server's certificate, if that is why the
/// request failed. rustls's error reaches reqwest's inside an `io::Error`
/// inside another (tokio-rustls's, then hyper-rustls's). An `io::Error`'s
/// `source()` is its inner error's `source()`, skipping the inner error
/// itself, so the walk steps into an `io::Error`'s inner error instead.
fn refused_certificate<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a rustls::Error> {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if let Some(refused @ rustls::Error::InvalidCertificate(_)) =
            error.downcast_ref::<rustls::Error>()
        {
            return Some(refused);
        }
        cause = match error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
        {
            Some(inner) => Some(inner),
            None => error.source(),
        };
    }
    None
}

/// An error with its causes, which say what actually went wrong.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
#[cfg(test)]
pub(crate) mod tests {
    //! The replies below follow Grafana's own definitions: `gettableAlert`
    //! and `alertStatus` in `pkg/services/ngalert/api/tooling/api.json`,
    //! and `RuleResponse`, `RuleGroup`, `AlertingRule` and `Rule` in
    //! `pkg/services/ngalert/api/tooling/definitions/prom.go` (grafana/grafana
    //! v13.3.2), with every required field, so the types read what Grafana
    //! sends and ignore what they don't use. The fake Grafana is wiremock's
    //! HTTP server.

    use super::*;

    use std::sync::Arc;

    use anyhow::{Result, anyhow};
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use wiremock::{
        Match, Mock, MockBuilder, MockGuard, MockServer, Request, ResponseTemplate,
        matchers::{header, method, path_regex, query_param},
    };

    /// The token the fake Grafana takes.
    pub const TOKEN: &str = "glsa_token";

    /// One firing alert as the Grafana Alertmanager lists it.
    pub fn alert(name: &str, severity: &str) -> String {
        format!(
            r#"{{
              "annotations": {{ "summary": "{name} is failing" }},
              "endsAt": "2026-12-07T10:19:00.000Z",
              "fingerprint": "{:016x}",
              "receivers": [{{ "name": "grafana-default-email" }}],
              "startsAt": "2026-12-07T10:00:00.000Z",
              "status": {{ "inhibitedBy": [], "silencedBy": [], "state": "active" }},
              "updatedAt": "2026-12-07T10:15:00.000Z",
              "generatorURL": "https://example.grafana.net/alerting/grafana/fe2kq0xy1abcde/view?orgId=1",
              "labels": {{
                "alertname": "{name}", "grafana_folder": "Infra", "severity": "{severity}",
                "__alert_rule_uid__": "fe2kq0xy1abcde"
              }}
            }}"#,
            name.len() * 7919 + severity.len()
        )
    }

    /// One alert rule as the Prometheus-compatible rules API lists it,
    /// with `limit_alerts=0`: no `alerts`.
    pub fn rule(uid: &str, name: &str, state: &str, health: &str) -> String {
        format!(
            r#"{{
              "state": "{state}",
              "name": "{name}",
              "query": "[{{\"refId\":\"A\",\"queryType\":\"\",\"relativeTimeRange\":{{\"from\":600,\"to\":0}},\"datasourceUid\":\"P1809F7CD0C75ACF3\",\"model\":{{\"expr\":\"up == 0\"}}}}]",
              "duration": 300,
              "annotations": {{ "summary": "{name}" }},
              "totals": {{ "normal": 2 }},
              "uid": "{uid}",
              "folderUid": "infra",
              "labels": {{ "severity": "critical" }},
              "health": "{health}",
              "type": "alerting",
              "lastEvaluation": "2026-12-07T10:15:00Z",
              "evaluationTime": 0.012,
              "isPaused": false
            }}"#
        )
    }

    pub fn rules_reply(rules: &[String]) -> String {
        format!(
            r#"{{
              "status": "success",
              "data": {{
                "groups": [{{
                  "name": "infra", "file": "Infra", "folderUid": "infra",
                  "rules": [{}],
                  "totals": {{}}, "interval": 60,
                  "lastEvaluation": "2026-12-07T10:15:00Z", "evaluationTime": 0.012
                }}],
                "totals": {{}}
              }}
            }}"#,
            rules.join(",")
        )
    }

    /// A reply with a JSON body, as Grafana sends them.
    pub fn json(status: u16, body: &str) -> ResponseTemplate {
        ResponseTemplate::new(status).set_body_raw(body.to_owned(), "application/json")
    }

    /// A request without `Authorization: Bearer <TOKEN>`.
    struct NotBearer;

    impl Match for NotBearer {
        fn matches(&self, request: &Request) -> bool {
            authorization(request) != Some(format!("Bearer {TOKEN}"))
        }
    }

    /// A GET of `api` below Grafana's address, with the token.
    fn authorized(api: &str) -> MockBuilder {
        Mock::given(method("GET"))
            .and(path_regex(format!("/{api}$")))
            .and(header("Authorization", format!("Bearer {TOKEN}")))
    }

    /// A Grafana as far as these requests go, over plain HTTP: it takes the
    /// token `TOKEN` and answers any other, or none, with Grafana's 401.
    pub struct FakeGrafana {
        pub server: MockServer,
        /// What it answers now; each is unmounted when dropped.
        answers: Vec<MockGuard>,
    }

    impl FakeGrafana {
        /// A Grafana with no alerts and no rules.
        pub async fn start() -> Self {
            let server = MockServer::start().await;
            Mock::given(NotBearer)
                .respond_with(json(401, r#"{"message":"invalid API key","traceID":""}"#))
                .mount(&server)
                .await;
            let mut grafana = Self {
                server,
                answers: Vec::new(),
            };
            grafana.answer(&[], &[]).await;
            grafana
        }

        /// Grafana's address.
        pub fn base(&self) -> Result<Url> {
            Ok(Url::parse(&format!("{}/", self.server.uri()))?)
        }

        /// Every alert list returns `alerts`, and every rule list `rules`,
        /// whatever it asked for, as Grafana before 12.4 does.
        pub async fn answer(&mut self, alerts: &[String], rules: &[String]) {
            self.answer_with(
                json(200, &format!("[{}]", alerts.join(","))),
                json(200, &rules_reply(rules)),
            )
            .await;
        }

        /// Every alert list gets `alerts`, and every rule list `rules`.
        pub async fn answer_with(&mut self, alerts: ResponseTemplate, rules: ResponseTemplate) {
            self.answers.clear();
            let alerts = authorized(ALERTS)
                .and(query_param("active", "true"))
                .and(query_param("silenced", "false"))
                .and(query_param("inhibited", "false"))
                .respond_with(alerts);
            let rules = authorized(RULES)
                .and(query_param("limit_alerts", "0"))
                .respond_with(rules);
            self.answers
                .push(self.server.register_as_scoped(alerts).await);
            self.answers
                .push(self.server.register_as_scoped(rules).await);
        }

        /// Every request with the token gets `reply` instead.
        pub async fn answer_every(&mut self, reply: ResponseTemplate) {
            self.answers.clear();
            let every = Mock::given(method("GET"))
                .and(header("Authorization", format!("Bearer {TOKEN}")))
                .respond_with(reply);
            self.answers
                .push(self.server.register_as_scoped(every).await);
        }

        /// Every request it has had, in order.
        pub async fn requests(&self) -> Result<Vec<Request>> {
            self.server
                .received_requests()
                .await
                .ok_or_else(|| anyhow!("wiremock records no requests"))
        }
    }

    /// The request's `Authorization` header.
    pub fn authorization(request: &Request) -> Option<String> {
        request
            .headers
            .get("Authorization")
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
    }

    fn query(request: &Request) -> Vec<(String, String)> {
        request.url.query_pairs().into_owned().collect()
    }

    fn bearer(token: &str) -> Result<HeaderValue> {
        Ok(HeaderValue::from_str(&format!("Bearer {token}"))?)
    }

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn replies_shaped_as_grafana_defines_them_decode() -> Result<()> {
        let alerts: Vec<Alert> = serde_json::from_str(&format!(
            "[{},{}]",
            alert("A", "critical"),
            alert("B", "warning")
        ))?;
        assert_eq!(alerts.len(), 2);

        let reply: RuleResponse = serde_json::from_str(&rules_reply(&[
            rule("a", "Disk full", "firing", "ok"),
            rule("b", "CPU", "inactive", "nodata"),
        ]))?;
        assert_eq!(reply.status, "success");
        // Grafana 11.6 has no `isPaused`, and every version leaves out an
        // empty `state`.
        let bare: AlertingRule = serde_json::from_str(
            r#"{ "uid": "c", "name": "Old", "health": "ok", "query": "", "type": "alerting",
                 "lastEvaluation": "0001-01-01T00:00:00Z", "evaluationTime": 0 }"#,
        )?;
        assert_eq!(State::from(&bare), State::Normal);
        Ok(())
    }

    #[test]
    fn each_state_and_health_maps_to_one_state() -> Result<()> {
        let state = |state: &str, health: &str| -> Result<State> {
            let rule: AlertingRule = serde_json::from_str(&rule("u", "n", state, health))?;
            Ok(State::from(&rule))
        };
        assert_eq!(state("inactive", "ok")?, State::Normal);
        assert_eq!(state("inactive", "unknown")?, State::Normal);
        assert_eq!(state("pending", "ok")?, State::Pending);
        assert_eq!(state("recovering", "ok")?, State::Recovering);
        assert_eq!(state("firing", "ok")?, State::Firing);
        // An error mapped to Alerting fires; the state comes first.
        assert_eq!(state("firing", "error")?, State::Firing);
        assert_eq!(state("inactive", "nodata")?, State::NoData);
        assert_eq!(state("inactive", "error")?, State::Error);
        let paused =
            rule("u", "n", "firing", "ok").replace(r#""isPaused": false"#, r#""isPaused": true"#);
        let paused: AlertingRule = serde_json::from_str(&paused)?;
        assert_eq!(State::from(&paused), State::Paused);
        assert_eq!(state("muted", "ok")?, State::Other("muted".to_owned()));
        Ok(())
    }

    #[tokio::test]
    async fn firing_alerts_are_asked_for_unsilenced_with_each_matcher() -> Result<()> {
        let mut fake = FakeGrafana::start().await;
        fake.answer(&[alert("A", "critical"), alert("B", "critical")], &[])
            .await;
        let grafana = Grafana::new(fake.base()?).map_err(|f| anyhow!("{f}"))?;
        let matchers = vec![
            r#"severity="critical""#.to_owned(),
            "team=~\"db|web\"".to_owned(),
        ];
        assert_eq!(grafana.firing(&bearer(TOKEN)?, &matchers).await, Ok(2));
        assert_eq!(grafana.firing(&bearer(TOKEN)?, &[]).await, Ok(2));

        let requests = fake.requests().await?;
        let [first, second] = requests.as_slice() else {
            return Err(anyhow!("requested {requests:?}"));
        };
        assert_eq!(first.method.as_str(), "GET");
        assert_eq!(first.url.path(), "/api/alertmanager/grafana/api/v2/alerts");
        assert_eq!(authorization(first).as_deref(), Some("Bearer glsa_token"));
        assert_eq!(
            query(first),
            pairs(&[
                ("active", "true"),
                ("silenced", "false"),
                ("inhibited", "false"),
                ("filter", r#"severity="critical""#),
                ("filter", "team=~\"db|web\""),
            ])
        );
        assert_eq!(
            query(second),
            pairs(&[
                ("active", "true"),
                ("silenced", "false"),
                ("inhibited", "false")
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn rules_are_asked_for_by_uid_and_picked_from_the_reply() -> Result<()> {
        let mut fake = FakeGrafana::start().await;
        // Every rule, as Grafana before 12.4 answers whatever `rule_uid` says.
        fake.answer(
            &[],
            &[
                rule("disk", "Disk full", "firing", "ok"),
                rule("cpu", "CPU high", "inactive", "error"),
                rule("other", "Other", "pending", "ok"),
            ],
        )
        .await;
        let grafana = Grafana::new(fake.base()?.join("grafana/")?).map_err(|f| anyhow!("{f}"))?;
        let uids = vec!["disk".to_owned(), "cpu".to_owned(), "gone".to_owned()];
        let rules = grafana
            .rules(&bearer(TOKEN)?, &uids)
            .await
            .map_err(|f| anyhow!("{f}"))?;
        assert_eq!(
            rules,
            Rules::from([
                (
                    "cpu".to_owned(),
                    Some(Rule {
                        name: "CPU high".to_owned(),
                        state: State::Error
                    })
                ),
                (
                    "disk".to_owned(),
                    Some(Rule {
                        name: "Disk full".to_owned(),
                        state: State::Firing
                    })
                ),
                // Asked for, and not listed: the rule is gone, or the
                // token may not read its folder.
                ("gone".to_owned(), None),
            ])
        );
        let requests = fake.requests().await?;
        let [request] = requests.as_slice() else {
            return Err(anyhow!("requested {requests:?}"));
        };
        assert_eq!(request.method.as_str(), "GET");
        // Below Grafana's sub-path.
        assert_eq!(
            request.url.path(),
            "/grafana/api/prometheus/grafana/api/v1/rules"
        );
        assert_eq!(authorization(request).as_deref(), Some("Bearer glsa_token"));
        assert_eq!(
            query(request),
            pairs(&[
                ("rule_uid", "disk"),
                ("rule_uid", "cpu"),
                ("rule_uid", "gone"),
                ("limit_alerts", "0"),
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn refusals_bad_matchers_and_errors_are_told_apart() -> Result<()> {
        let mut fake = FakeGrafana::start().await;
        let grafana = Grafana::new(fake.base()?).map_err(|f| anyhow!("{f}"))?;
        let good = bearer(TOKEN)?;
        assert_eq!(
            grafana.firing(&bearer("old")?, &[]).await,
            Err(Failure::Refused(401))
        );
        fake.answer_every(json(403, r#"{"message":"Permission denied"}"#))
            .await;
        let refused = grafana.firing(&good, &[]).await;
        assert_eq!(refused, Err(Failure::Refused(403)));
        assert_eq!(
            refused.map_err(|failure| failure.face()),
            Err("Grafana\nNO ACCESS".to_owned())
        );
        fake.answer_every(json(
            400,
            r#"{"message":"bad matcher format: severity","error":"bad matcher format"}"#,
        ))
        .await;
        assert_eq!(
            grafana.firing(&good, &["severity".to_owned()]).await,
            Err(Failure::BadMatchers(
                "bad matcher format: severity".to_owned()
            ))
        );
        fake.answer_every(json(503, "{}")).await;
        assert_eq!(grafana.firing(&good, &[]).await, Err(Failure::Status(503)));
        // A login page, or anything else that is not the list.
        fake.answer_every(json(200, r#"{"groups":[]}"#)).await;
        assert!(matches!(
            grafana.firing(&good, &[]).await,
            Err(Failure::BadReply(_))
        ));
        fake.answer_every(json(
            200,
            r#"{"status":"error","errorType":"server_error","error":"failure getting rules"}"#,
        ))
        .await;
        assert!(matches!(
            grafana.rules(&good, &["a".to_owned()]).await,
            Err(Failure::BadReply(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_and_says_where_grafana_moved() -> Result<()> {
        let mut fake = FakeGrafana::start().await;
        fake.answer_every(
            ResponseTemplate::new(302).insert_header("Location", "http://elsewhere.invalid/"),
        )
        .await;
        let grafana = Grafana::new(fake.base()?).map_err(|f| anyhow!("{f}"))?;
        let moved = grafana.firing(&bearer(TOKEN)?, &[]).await;
        assert_eq!(
            moved,
            Err(Failure::Moved(Some("http://elsewhere.invalid/".to_owned())))
        );
        assert_eq!(
            moved.map_err(|failure| failure.face()),
            Err("Grafana\nMOVED".to_owned())
        );
        // Asked once, and not again at the new address.
        assert_eq!(fake.requests().await?.len(), 1);

        // What the log shows of a `Location`: its first 200 characters,
        // control characters escaped. A header can't hold a line break, but
        // can hold a tab and, in UTF-8, C1 controls such as CSI (U+009B).
        let far = format!("https://grafana.example.com/\t\u{9b}31m{}", "x".repeat(300));
        fake.answer_every(
            ResponseTemplate::new(301)
                .insert_header("Location", HeaderValue::from_bytes(far.as_bytes())?),
        )
        .await;
        let shown = format!(
            "https://grafana.example.com/\\t\\u{{9b}}31m{}…",
            "x".repeat(167)
        );
        let moved = grafana.firing(&bearer(TOKEN)?, &[]).await;
        assert_eq!(moved, Err(Failure::Moved(Some(shown.clone()))));
        let logged = moved.err().map(|failure| failure.to_string());
        assert!(
            logged
                .as_deref()
                .is_some_and(|logged| logged.contains(&format!("redirects to {shown}: set url"))),
            "{logged:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_grafana_that_is_not_there_is_offline_alike_for_every_request() -> Result<()> {
        // Port 0, where no server can listen, so every connection fails
        // alike and at once. A port that was free and given back could be
        // taken by another test meanwhile and answer one of the requests.
        let grafana =
            Grafana::new(Url::parse("http://127.0.0.1:0/")?).map_err(|f| anyhow!("{f}"))?;
        let token = bearer(TOKEN)?;
        let failure = grafana.firing(&token, &[]).await.err();
        assert!(matches!(failure, Some(Failure::Offline(_))), "{failure:?}");
        // One outage is one problem, logged once, whichever request met it.
        assert_eq!(
            grafana.rules(&token, &["a".to_owned()]).await.err(),
            failure
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_certificate_no_root_vouches_for_is_a_bad_certificate() -> Result<()> {
        // A Grafana whose self-signed certificate names its address, as one
        // signed by a private CA that is not in the system's trust store
        // looks to the client: issued by no one it trusts.
        let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()])?;
        let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        #[expect(deprecated, reason = "the provider reqwest's client uses")]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()?
                .with_no_client_auth()
                .with_single_cert(vec![made.cert.der().clone()], key.into())?,
        );
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        // rustls's own server side of the handshake, for the one connection.
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut tls = rustls::ServerConnection::new(config)?;
            // Fails once the client refuses the certificate.
            while tls.is_handshaking() && tls.complete_io(&mut stream).is_ok() {}
            Ok(())
        });
        let grafana = Grafana::new(Url::parse(&format!("https://127.0.0.1:{port}/"))?)
            .map_err(|f| anyhow!("{f}"))?;
        let failure = grafana.firing(&bearer(TOKEN)?, &[]).await.err();
        server
            .join()
            .map_err(|_| anyhow!("the TLS server panicked"))??;
        let Some(Failure::BadCert(why)) = &failure else {
            return Err(anyhow!("{failure:?}"));
        };
        assert!(why.contains("UnknownIssuer"), "{why}");
        let failure = Failure::BadCert(why.clone());
        assert_eq!(failure.face(), "Grafana\nBAD CERT");
        assert!(
            failure.to_string().contains("system's trust store"),
            "{failure}"
        );
        Ok(())
    }

    #[test]
    fn pages_open_below_grafanas_address() -> Result<()> {
        let base = Url::parse("https://example.com/grafana/")?;
        // The Grafana-managed Alertmanager's alerts, which a firing key
        // counts, not another Alertmanager's.
        assert_eq!(
            alerts_page(&base, "").map(String::from),
            Some("https://example.com/grafana/alerting/groups?alertmanager=grafana".to_owned())
        );
        assert_eq!(
            alerts_page(&base, r#" severity="critical" "#).map(String::from),
            Some(
                "https://example.com/grafana/alerting/groups?alertmanager=grafana&queryString=severity%3D%22critical%22"
                    .to_owned()
            )
        );
        assert_eq!(
            rule_page(&base, "fe2kq0xy1abcde").map(String::from),
            Some("https://example.com/grafana/alerting/grafana/fe2kq0xy1abcde/view".to_owned())
        );
        // A uid is one path segment, whatever it holds.
        assert_eq!(
            rule_page(&Url::parse("http://grafana.lan:3000/")?, "a/b?c").map(String::from),
            Some("http://grafana.lan:3000/alerting/grafana/a%2Fb%3Fc/view".to_owned())
        );
        Ok(())
    }
}
