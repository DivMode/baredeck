//! The console's local Network Integration API (UniFi Network 11.1.61) —
//! plus `/proxy/network/api/s/<site>/stat/device-basic` when the device list
//! omits the `gateway` feature and the gateway is not yet known: only the
//! requests and fields the keys use. Every request is a GET with the
//! `X-API-KEY` header, follows no redirect, gives up after 8 seconds and
//! reads at most 2 MB.

use std::{sync::Arc, time::Duration};

use reqwest::{Response, Url, header::HeaderValue, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    failure::Failure,
    tls::{self, Pin},
};

const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_REPLY: usize = 2 * 1024 * 1024;
/// The most items a page holds.
const PAGE: &str = "200";
/// The most pages read for one list, so a reply that never ends the list
/// can't keep the plugin asking.
const MOST_PAGES: usize = 50;

/// `Site overview page`, `Adopted device overview page`: the fields used.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub data: Vec<T>,
    pub total_count: u64,
}

/// `Client overview page` read for its count alone.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: u64,
}

/// `Site overview`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Site {
    pub id: String,
    pub internal_reference: String,
    pub name: String,
}

/// `Adopted device overview`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub mac_address: String,
    pub state: String,
    pub features: Vec<String>,
}

/// One entry of `/proxy/network/api/s/<site>/stat/device-basic`.
#[derive(Debug, Deserialize)]
struct BasicDevice {
    mac: String,
    #[serde(rename = "type")]
    kind: String,
    in_gateway_mode: Option<bool>,
}

impl BasicDevice {
    fn is_gateway(&self) -> bool {
        matches!(self.kind.as_str(), "udm" | "ugw" | "uxg") && self.in_gateway_mode != Some(false)
    }
}

/// The `{ "data": [...] }` envelope of `stat/device-basic`.
#[derive(Debug, Deserialize)]
struct BasicDevices {
    data: Vec<BasicDevice>,
}

/// `Latest statistics for a device`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LatestStatistics {
    cpu_utilization_pct: Option<f64>,
    memory_utilization_pct: Option<f64>,
    uplink: Option<UplinkStatistics>,
}

/// `Latest statistics for a device uplink interface`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UplinkStatistics {
    tx_rate_bps: Option<u64>,
    rx_rate_bps: Option<u64>,
}

/// Which clients a count covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    All,
    Wired,
    Wireless,
}

impl Kind {
    /// The `filter` for this kind: the client's `type`, which the API lists
    /// as filterable with `eq`.
    fn filter(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Wired => Some("type.eq('WIRED')"),
            Self::Wireless => Some("type.eq('WIRELESS')"),
        }
    }
}

/// The site's adopted devices, as the devices and gateway keys show them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Devices {
    pub online: usize,
    /// Devices the console cannot reach. A device updating, adopting or
    /// getting ready is neither online nor offline.
    pub offline: usize,
    pub total: usize,
    pub gateway: Option<Gateway>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gateway {
    pub id: String,
    /// The device `state`, such as `ONLINE` or `UPDATING`.
    pub state: String,
}

impl From<&Device> for Gateway {
    fn from(device: &Device) -> Self {
        Self {
            id: device.id.clone(),
            state: device.state.clone(),
        }
    }
}

/// The single Integration API device whose `macAddress` matches a gateway
/// entry from `stat/device-basic`, if there is exactly one.
fn gateway_by_mac(devices: &[Device], basic: &[BasicDevice]) -> Option<Gateway> {
    let mut matches = devices.iter().filter(|device| {
        basic
            .iter()
            .any(|entry| entry.is_gateway() && device.mac_address.eq_ignore_ascii_case(&entry.mac))
    });
    match (matches.next(), matches.next()) {
        (Some(device), None) => Some(Gateway::from(device)),
        _ => None,
    }
}

impl From<Vec<Device>> for Devices {
    fn from(devices: Vec<Device>) -> Self {
        Self {
            online: devices
                .iter()
                .filter(|device| device.state == "ONLINE")
                .count(),
            offline: devices
                .iter()
                .filter(|device| {
                    matches!(
                        device.state.as_str(),
                        "OFFLINE" | "CONNECTION_INTERRUPTED" | "ISOLATED"
                    )
                })
                .count(),
            total: devices.len(),
            gateway: devices
                .into_iter()
                .find(|device| device.features.iter().any(|feature| feature == "gateway"))
                .map(|device| Gateway {
                    id: device.id,
                    state: device.state,
                }),
        }
    }
}

/// The gateway's latest statistics.
#[derive(Clone, Debug, PartialEq)]
pub struct Statistics {
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    /// WAN rates in bits per second: received is download, sent is upload.
    pub download: Option<u64>,
    pub upload: Option<u64>,
}

impl From<LatestStatistics> for Statistics {
    fn from(latest: LatestStatistics) -> Self {
        Self {
            cpu: latest.cpu_utilization_pct,
            memory: latest.memory_utilization_pct,
            download: latest.uplink.as_ref().and_then(|uplink| uplink.rx_rate_bps),
            upload: latest.uplink.as_ref().and_then(|uplink| uplink.tx_rate_bps),
        }
    }
}

/// The chosen site: its Integration API `id` and its `internalReference`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChosenSite {
    pub id: String,
    pub internal_reference: String,
}

/// The site `wanted` names by id or `internalReference`; without one, the
/// site whose `internalReference` is `default`, else the first.
pub fn choose_site(sites: &[Site], wanted: Option<&str>) -> Result<ChosenSite, Failure> {
    let chosen = match wanted {
        Some(wanted) => sites
            .iter()
            .find(|site| site.id == wanted || site.internal_reference == wanted),
        None => sites
            .iter()
            .find(|site| site.internal_reference == "default")
            .or(sites.first()),
    };
    chosen
        .map(|site| ChosenSite {
            id: site.id.clone(),
            internal_reference: site.internal_reference.clone(),
        })
        .ok_or_else(|| {
            let known: Vec<String> = sites
                .iter()
                .map(|site| format!("{} ({})", site.internal_reference, site.name))
                .collect();
            Failure::NoSite(match wanted {
                Some(wanted) if !known.is_empty() => format!(
                    "no site has the id or internalReference {wanted}; the console has {}",
                    known.join(", ")
                ),
                _ => "the console has no sites".to_owned(),
            })
        })
}

/// A client for one console, trusting only the pinned certificate.
#[derive(Clone)]
pub struct Console {
    http: reqwest::Client,
    base: Url,
    origin: Url,
    pin: Arc<Pin>,
}

impl Console {
    pub fn new(base: Url, pin: Arc<Pin>) -> Result<Self, Failure> {
        let tls = tls::client_config(Arc::clone(&pin))
            .map_err(|error| Failure::Offline(format!("TLS can't be set up: {error}")))?;
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .redirect(Policy::none())
            // The console is on the local network.
            .no_proxy()
            .connect_timeout(TIMEOUT)
            .timeout(TIMEOUT)
            .build()
            .map_err(|error| {
                Failure::Offline(format!("HTTP can't be set up: {}", chain(&error)))
            })?;
        let mut origin = base.clone();
        origin.set_path("");
        origin.set_query(None);
        origin.set_fragment(None);
        Ok(Self {
            http,
            base,
            origin,
            pin,
        })
    }

    pub async fn sites(&self, key: &HeaderValue) -> Result<Vec<Site>, Failure> {
        let page: Page<Site> = self
            .get(&self.base, key, &["sites"], &[("limit", PAGE)])
            .await?;
        Ok(page.data)
    }

    pub async fn clients(&self, key: &HeaderValue, site: &str, kind: Kind) -> Result<u64, Failure> {
        let mut query = vec![("limit", "1")];
        query.extend(kind.filter().map(|filter| ("filter", filter)));
        let count: Count = self
            .get(&self.base, key, &["sites", site, "clients"], &query)
            .await?;
        Ok(count.total_count)
    }

    /// Every adopted device, page by page until `totalCount` of them have
    /// come or a page is empty. When no device carries the `gateway` feature
    /// and `known_gateway` is not among them, falls back to `stat/device-basic`.
    pub async fn devices(
        &self,
        key: &HeaderValue,
        site: &ChosenSite,
        known_gateway: Option<&str>,
    ) -> Result<Devices, Failure> {
        let mut devices: Vec<Device> = Vec::new();
        for _ in 0..MOST_PAGES {
            let offset = devices.len().to_string();
            let page: Page<Device> = self
                .get(
                    &self.base,
                    key,
                    &["sites", &site.id, "devices"],
                    &[("limit", PAGE), ("offset", &offset)],
                )
                .await?;
            let ended = page.data.is_empty();
            devices.extend(page.data);
            if ended || devices.len() as u64 >= page.total_count {
                return self
                    .summarize_devices(key, site, known_gateway, devices)
                    .await;
            }
        }
        Err(Failure::BadReply(format!(
            "the device list did not end within {MOST_PAGES} pages"
        )))
    }

    async fn summarize_devices(
        &self,
        key: &HeaderValue,
        site: &ChosenSite,
        known_gateway: Option<&str>,
        devices: Vec<Device>,
    ) -> Result<Devices, Failure> {
        let fallback_gateway = if devices
            .iter()
            .any(|device| device.features.iter().any(|feature| feature == "gateway"))
        {
            None
        } else if let Some(known) = known_gateway.and_then(|id| {
            devices
                .iter()
                .find(|device| device.id == id)
                .map(Gateway::from)
        }) {
            Some(known)
        } else if devices.is_empty() {
            None
        } else {
            self.gateway_from_basic(key, &site.internal_reference, &devices)
                .await?
        };
        let mut summary = Devices::from(devices);
        if summary.gateway.is_none() {
            summary.gateway = fallback_gateway;
        }
        Ok(summary)
    }

    async fn gateway_from_basic(
        &self,
        key: &HeaderValue,
        site_reference: &str,
        devices: &[Device],
    ) -> Result<Option<Gateway>, Failure> {
        let path = [
            "proxy",
            "network",
            "api",
            "s",
            site_reference,
            "stat",
            "device-basic",
        ];
        // The device list has just accepted the key, so a refusal here means
        // the key can't read this list, not that it is wrong: like a missing
        // or unreadable list, it leaves the site without a gateway rather
        // than failing the devices key.
        match self
            .get::<BasicDevices>(&self.origin, key, &path, &[])
            .await
        {
            Ok(basic) => Ok(gateway_by_mac(devices, &basic.data)),
            Err(Failure::Status(_) | Failure::BadReply(_) | Failure::BadKey(_)) => Ok(None),
            Err(failure) => Err(failure),
        }
    }

    pub async fn statistics(
        &self,
        key: &HeaderValue,
        site: &str,
        device: &str,
    ) -> Result<Statistics, Failure> {
        let path = ["sites", site, "devices", device, "statistics", "latest"];
        let latest: LatestStatistics = self.get(&self.base, key, &path, &[]).await?;
        Ok(latest.into())
    }

    async fn get<T: DeserializeOwned>(
        &self,
        base: &Url,
        key: &HeaderValue,
        path: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T, Failure> {
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|()| Failure::BadConsole("it can't hold a path".to_owned()))?
            .pop_if_empty()
            .extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let response = self
            .http
            .get(url)
            .header("X-API-KEY", key.clone())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| self.unreachable(error))?;
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403) {
            return Err(Failure::BadKey(status.as_u16()));
        }
        if !status.is_success() {
            return Err(Failure::Status(status.as_u16()));
        }
        let body = self.body(response).await?;
        serde_json::from_slice(&body).map_err(|error| Failure::BadReply(error.to_string()))
    }

    /// The reply's body, refused once it passes `MAX_REPLY`.
    async fn body(&self, mut response: Response) -> Result<Vec<u8>, Failure> {
        let too_big = || Failure::BadReply("it is over 2 MB".to_owned());
        if response
            .content_length()
            .is_some_and(|length| length > MAX_REPLY as u64)
        {
            return Err(too_big());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.unreachable(error))?
        {
            if body.len() + chunk.len() > MAX_REPLY {
                return Err(too_big());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// A request that got no reply: the pin refused the console, or it
    /// could not be reached. The detail leaves out the URL, so one outage
    /// reads the same for every request and is logged once.
    fn unreachable(&self, error: reqwest::Error) -> Failure {
        match self.pin.take_refused() {
            Some(refused) => Failure::CertChanged {
                console: crate::config::origin(&self.base),
                refused,
            },
            None => Failure::Offline(chain(&error.without_url())),
        }
    }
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
    //! The replies below are built from the OpenAPI document's schemas
    //! (UniFi Network 11.1.61), with every required field, so the types
    //! read what a console sends and ignore what they don't use.

    use super::*;
    use crate::testing::Certified;

    use anyhow::{Result, anyhow};
    use std::collections::BTreeMap;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    pub const SITE: &str = "88f7af54-98f8-306a-a1c7-c9349722b1f6";
    pub const GATEWAY: &str = "1a2b3c4d-0000-4000-8000-00000000000a";

    pub fn sites_reply() -> String {
        r#"{
          "offset": 0, "limit": 200, "count": 2, "totalCount": 2,
          "data": [
            { "id": "6a8c1f0e-2b7d-4c3a-9e5f-0d1c2b3a4f5e", "internalReference": "lab", "name": "Lab" },
            { "id": "88f7af54-98f8-306a-a1c7-c9349722b1f6", "internalReference": "default", "name": "Default" }
          ]
        }"#
        .to_owned()
    }

    pub fn clients_reply(total: u64) -> String {
        format!(
            r#"{{
              "offset": 0, "limit": 1, "count": 1, "totalCount": {total},
              "data": [
                {{ "type": "WIRED", "id": "497f6eca-6276-4993-bfeb-53cbbbba6f08", "name": "NAS",
                   "connectedAt": "2025-06-12T08:00:00Z", "ipAddress": "192.168.1.20",
                   "access": {{ "type": "DEFAULT" }}, "macAddress": "00:11:32:aa:bb:cc",
                   "uplinkDeviceId": "1a2b3c4d-0000-4000-8000-00000000000b" }}
              ]
            }}"#
        )
    }

    /// The site's three devices, in pages of at most two from `offset`, as
    /// a console that caps its pages below the `limit` asked for sends
    /// them: the gateway on the first page, the offline access point on the
    /// second.
    pub fn devices_reply(offset: usize) -> String {
        const DEVICES: [&str; 3] = [
            r#"{ "id": "1a2b3c4d-0000-4000-8000-00000000000b", "macAddress": "94:2a:6f:26:c6:ca",
              "ipAddress": "192.168.1.2", "name": "Switch", "model": "USW Lite 8 PoE",
              "state": "ONLINE", "supported": true, "firmwareVersion": "7.1.26",
              "firmwareUpdatable": false, "features": ["switching"], "interfaces": ["ports"] }"#,
            r#"{ "id": "1a2b3c4d-0000-4000-8000-00000000000a", "macAddress": "94:2a:6f:26:c6:c0",
              "ipAddress": "192.168.1.1", "name": "Dream Machine", "model": "UDM Pro",
              "state": "ONLINE", "supported": true, "firmwareVersion": "4.1.13",
              "firmwareUpdatable": true, "features": ["switching", "gateway"], "interfaces": ["ports"] }"#,
            r#"{ "id": "1a2b3c4d-0000-4000-8000-00000000000c", "macAddress": "94:2a:6f:26:c6:d1",
              "ipAddress": "192.168.1.3", "name": "Hall AP", "model": "U7 Pro",
              "state": "OFFLINE", "supported": true, "firmwareVersion": "8.0.19",
              "firmwareUpdatable": false, "features": ["accessPoint"], "interfaces": ["radios"] }"#,
        ];
        let page: Vec<&str> = DEVICES.iter().skip(offset).take(2).copied().collect();
        format!(
            r#"{{ "offset": {offset}, "limit": 2, "count": {}, "totalCount": {}, "data": [{}] }}"#,
            page.len(),
            DEVICES.len(),
            page.join(",")
        )
    }

    pub fn statistics_reply() -> String {
        r#"{
          "uptimeSec": 864000,
          "lastHeartbeatAt": "2025-06-12T10:15:00Z",
          "nextHeartbeatAt": "2025-06-12T10:15:10.250Z",
          "loadAverage1Min": 0.4, "loadAverage5Min": 0.35, "loadAverage15Min": 0.3,
          "cpuUtilizationPct": 12.4,
          "memoryUtilizationPct": 48.6,
          "uplink": { "txRateBps": 4500000, "rxRateBps": 94200000 },
          "interfaces": { "radios": [] }
        }"#
        .to_owned()
    }

    #[test]
    fn replies_shaped_as_the_spec_documents_them_decode() -> Result<()> {
        let sites: Page<Site> = serde_json::from_str(&sites_reply())?;
        assert_eq!(
            choose_site(&sites.data, None),
            Ok(ChosenSite {
                id: SITE.to_owned(),
                internal_reference: "default".to_owned(),
            })
        );

        let count: Count = serde_json::from_str(&clients_reply(42))?;
        assert_eq!(count.total_count, 42);

        let first: Page<Device> = serde_json::from_str(&devices_reply(0))?;
        let second: Page<Device> = serde_json::from_str(&devices_reply(2))?;
        assert_eq!(
            (first.total_count, first.data.len(), second.data.len()),
            (3, 2, 1)
        );
        assert_eq!(
            Devices::from(
                first
                    .data
                    .into_iter()
                    .chain(second.data)
                    .collect::<Vec<_>>()
            ),
            Devices {
                online: 2,
                offline: 1,
                total: 3,
                gateway: Some(Gateway {
                    id: GATEWAY.to_owned(),
                    state: "ONLINE".to_owned(),
                }),
            }
        );

        let latest: LatestStatistics = serde_json::from_str(&statistics_reply())?;
        assert_eq!(
            Statistics::from(latest),
            Statistics {
                cpu: Some(12.4),
                memory: Some(48.6),
                download: Some(94_200_000),
                upload: Some(4_500_000),
            }
        );
        // Only `interfaces` is required in the statistics.
        let bare: LatestStatistics = serde_json::from_str(r#"{ "interfaces": {} }"#)?;
        assert_eq!(Statistics::from(bare).download, None);
        Ok(())
    }

    #[test]
    fn a_site_is_chosen_by_id_or_reference_else_the_default() -> Result<()> {
        let sites: Page<Site> = serde_json::from_str(&sites_reply())?;
        let lab = ChosenSite {
            id: "6a8c1f0e-2b7d-4c3a-9e5f-0d1c2b3a4f5e".to_owned(),
            internal_reference: "lab".to_owned(),
        };
        assert_eq!(choose_site(&sites.data, Some("lab")), Ok(lab.clone()));
        assert_eq!(choose_site(&sites.data, Some(&lab.id)), Ok(lab.clone()));
        assert!(matches!(
            choose_site(&sites.data, Some("home")),
            Err(Failure::NoSite(_))
        ));
        // Without a site called default, the first.
        assert_eq!(choose_site(&sites.data[..1], None), Ok(lab));
        assert!(matches!(choose_site(&[], None), Err(Failure::NoSite(_))));
        Ok(())
    }

    /// One request the fake console saw.
    #[derive(Debug)]
    pub struct Seen {
        pub method: String,
        pub target: String,
        pub key: Option<String>,
    }

    /// A UniFi console as far as these requests go: HTTPS with `certified`,
    /// API key `key`, the spec-shaped replies above. It answers until the
    /// test ends and reports each request it read.
    pub async fn fake_console(
        certified: &Certified,
        key: &'static str,
    ) -> Result<(Url, tokio::sync::mpsc::UnboundedReceiver<Seen>)> {
        fake_console_with(certified, key, reply).await
    }

    pub async fn fake_console_with(
        certified: &Certified,
        key: &'static str,
        responder: fn(&str) -> (&'static str, String),
    ) -> Result<(Url, tokio::sync::mpsc::UnboundedReceiver<Seen>)> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let base = Url::parse(&format!("https://{}/", listener.local_addr()?))?;
        let acceptor = certified.acceptor()?;
        let (report, seen) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let report = report.clone();
                tokio::spawn(async move {
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "a client that hangs up, or refuses the certificate, ends only its own connection"
                    )]
                    let _ = answer(acceptor, stream, key, responder, report).await;
                });
            }
        });
        Ok((base, seen))
    }

    /// Reads one request and answers it.
    async fn answer(
        acceptor: tokio_rustls::TlsAcceptor,
        stream: tokio::net::TcpStream,
        key: &str,
        responder: fn(&str) -> (&'static str, String),
        report: tokio::sync::mpsc::UnboundedSender<Seen>,
    ) -> Result<()> {
        let mut stream = acceptor.accept(stream).await?;
        let mut head = Vec::new();
        let mut byte = [0; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await?;
            head.push(byte[0]);
        }
        let head = String::from_utf8(head)?;
        let mut lines = head.lines();
        let mut request = lines.next().unwrap_or_default().split(' ');
        let method = request.next().unwrap_or_default().to_owned();
        let target = request.next().unwrap_or_default().to_owned();
        let headers: BTreeMap<String, String> = lines
            .filter_map(|line| line.split_once(": "))
            .map(|(name, value)| (name.to_lowercase(), value.to_owned()))
            .collect();
        let given = headers.get("x-api-key").cloned();
        let (status, body) = if given.as_deref() == Some(key) {
            responder(&target)
        } else {
            (
                "401 Unauthorized",
                r#"{"statusCode":401,"statusName":"UNAUTHORIZED","message":"Unauthorized"}"#
                    .to_owned(),
            )
        };
        report.send(Seen {
            method,
            target,
            key: given,
        })?;
        let text = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(text.as_bytes()).await?;
        stream.shutdown().await?;
        Ok(())
    }

    pub fn reply(target: &str) -> (&'static str, String) {
        const API: &str = "/proxy/network/integration/v1";
        let site = format!("{API}/sites/{SITE}");
        let body = match target {
            _ if target == format!("{API}/sites?limit=200") => sites_reply(),
            _ if target == format!("{site}/clients?limit=1") => clients_reply(42),
            _ if target == format!("{site}/clients?limit=1&filter=type.eq%28%27WIRED%27%29") => {
                clients_reply(17)
            }
            _ if target == format!("{site}/clients?limit=1&filter=type.eq%28%27WIRELESS%27%29") => {
                clients_reply(25)
            }
            _ if target == format!("{site}/devices?limit=200&offset=0") => devices_reply(0),
            _ if target == format!("{site}/devices?limit=200&offset=2") => devices_reply(2),
            _ if target == format!("{site}/devices/{GATEWAY}/statistics/latest") => {
                statistics_reply()
            }
            _ => {
                return (
                    "404 Not Found",
                    r#"{"statusCode":404,"statusName":"NOT_FOUND","message":"Not found"}"#
                        .to_owned(),
                );
            }
        };
        ("200 OK", body)
    }

    /// A console whose single device omits the `gateway` feature and is
    /// identified through `stat/device-basic` instead.
    pub fn unmarked_gateway_reply(target: &str) -> (&'static str, String) {
        const API: &str = "/proxy/network/integration/v1";
        if target == format!("{API}/sites/{SITE}/devices?limit=200&offset=0") {
            return (
                "200 OK",
                format!(
                    r#"{{ "offset": 0, "limit": 200, "count": 1, "totalCount": 1, "data": [
                      {{ "id": "{GATEWAY}", "macAddress": "94:2a:6f:26:c6:c0",
                         "ipAddress": "192.168.1.1", "name": "Gateway", "model": "UCG",
                         "state": "ONLINE", "supported": true, "firmwareVersion": "4.1.13",
                         "firmwareUpdatable": false, "features": ["switching", "accessPoint"],
                         "interfaces": ["ports", "radios"] }}
                    ] }}"#
                ),
            );
        }
        if target == "/proxy/network/api/s/default/stat/device-basic" {
            return (
                "200 OK",
                r#"{"meta":{"rc":"ok"},"data":[{"mac":"94:2a:6f:26:c6:c0","state":1,"adopted":true,"disabled":false,"type":"udm","model":"UCG","in_gateway_mode":true,"name":"Gateway"}]}"#
                    .to_owned(),
            );
        }
        reply(target)
    }

    fn api(base: &Url) -> Result<Url> {
        Ok(base.join("proxy/network/integration/v1/")?)
    }

    fn key(text: &str) -> Result<HeaderValue> {
        Ok(HeaderValue::from_str(text)?)
    }

    #[tokio::test]
    async fn every_endpoint_is_read_with_the_key_and_the_first_certificate_pinned() -> Result<()> {
        let certified = Certified::new()?;
        let (base, mut seen) = fake_console(&certified, "the-key").await?;
        let pin = Arc::new(Pin::default());
        let console = Console::new(api(&base)?, Arc::clone(&pin)).map_err(|f| anyhow!("{f}"))?;
        let key = key("the-key")?;
        let fail = |failure: Failure| anyhow!("{failure}");

        let sites = console.sites(&key).await.map_err(fail)?;
        let site = choose_site(&sites, None).map_err(fail)?;
        assert_eq!(pin.take_learned(), Some(certified.fingerprint()));
        assert_eq!(
            console
                .clients(&key, &site.id, Kind::All)
                .await
                .map_err(fail)?,
            42
        );
        assert_eq!(
            console
                .clients(&key, &site.id, Kind::Wired)
                .await
                .map_err(fail)?,
            17
        );
        assert_eq!(
            console
                .clients(&key, &site.id, Kind::Wireless)
                .await
                .map_err(fail)?,
            25
        );
        // Two pages: the offline access point is only on the second.
        let devices = console.devices(&key, &site, None).await.map_err(fail)?;
        assert_eq!((devices.online, devices.total), (2, 3));
        let gateway = devices.gateway.ok_or_else(|| anyhow!("no gateway"))?;
        let statistics = console
            .statistics(&key, &site.id, &gateway.id)
            .await
            .map_err(fail)?;
        assert_eq!(statistics.download, Some(94_200_000));

        let mut targets = Vec::new();
        while let Ok(request) = seen.try_recv() {
            assert_eq!(request.method, "GET");
            assert_eq!(
                request.key.as_deref(),
                Some("the-key"),
                "{}",
                request.target
            );
            targets.push(request.target);
        }
        let devices = format!("/proxy/network/integration/v1/sites/{SITE}/devices?limit=200");
        assert_eq!(targets.len(), 7);
        assert_eq!(targets[4], format!("{devices}&offset=0"));
        assert_eq!(targets[5], format!("{devices}&offset=2"));
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_key_and_a_changed_certificate_are_told_apart() -> Result<()> {
        let certified = Certified::new()?;
        let (base, _seen) = fake_console(&certified, "the-key").await?;

        let console = Console::new(
            api(&base)?,
            Arc::new(Pin::new(Some(certified.fingerprint()))),
        )
        .map_err(|f| anyhow!("{f}"))?;
        assert_eq!(
            console.sites(&key("old-key")?).await.err(),
            Some(Failure::BadKey(401))
        );

        let pinned = Certified::new()?.fingerprint();
        let console = Console::new(api(&base)?, Arc::new(Pin::new(Some(pinned))))
            .map_err(|f| anyhow!("{f}"))?;
        let refused = console.sites(&key("the-key")?).await.err();
        assert_eq!(
            refused,
            Some(Failure::CertChanged {
                console: base.origin().ascii_serialization(),
                refused: tls::Refused {
                    seen: certified.fingerprint(),
                    pinned,
                },
            })
        );
        assert_eq!(
            refused.map(|failure| failure.face()),
            Some("UniFi\nCERT CHANGED".to_owned())
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_console_that_is_not_there_is_offline_alike_for_every_request() -> Result<()> {
        // Port 0, where no server can listen, so every connection fails
        // alike and at once. A port that was free and given back could be
        // taken by another test meanwhile and answer one of the requests.
        let base = Url::parse("https://127.0.0.1:0/")?;
        let console =
            Console::new(api(&base)?, Arc::new(Pin::default())).map_err(|f| anyhow!("{f}"))?;
        let key = key("the-key")?;
        let failure = console.sites(&key).await.err();
        assert!(matches!(failure, Some(Failure::Offline(_))), "{failure:?}");
        // One outage is one problem, logged once, whichever request met it.
        let site = ChosenSite {
            id: SITE.to_owned(),
            internal_reference: "default".to_owned(),
        };
        assert_eq!(console.devices(&key, &site, None).await.err(), failure);
        Ok(())
    }

    fn non_gateway_udm_reply(target: &str) -> (&'static str, String) {
        if target == "/proxy/network/api/s/default/stat/device-basic" {
            return (
                "200 OK",
                r#"{"meta":{"rc":"ok"},"data":[{"mac":"94:2a:6f:26:c6:c0","state":1,"adopted":true,"disabled":false,"type":"udm","model":"UCG","in_gateway_mode":false,"name":"Gateway"}]}"#
                    .to_owned(),
            );
        }
        unmarked_gateway_reply(target)
    }

    #[tokio::test]
    async fn a_udm_not_in_gateway_mode_gives_no_gateway() -> Result<()> {
        let certified = Certified::new()?;
        let (base, _seen) = fake_console_with(&certified, "the-key", non_gateway_udm_reply).await?;
        let console =
            Console::new(api(&base)?, Arc::new(Pin::default())).map_err(|f| anyhow!("{f}"))?;
        let key = key("the-key")?;
        let site = ChosenSite {
            id: SITE.to_owned(),
            internal_reference: "default".to_owned(),
        };
        let devices = console
            .devices(&key, &site, None)
            .await
            .map_err(|f| anyhow!("{f}"))?;
        assert_eq!(devices.gateway, None);
        assert_eq!((devices.online, devices.total), (1, 1));
        Ok(())
    }

    fn refused_basic_reply(target: &str) -> (&'static str, String) {
        if target == "/proxy/network/api/s/default/stat/device-basic" {
            return ("403 Forbidden", r#"{"meta":{"rc":"error"}}"#.to_owned());
        }
        unmarked_gateway_reply(target)
    }

    fn missing_basic_reply(target: &str) -> (&'static str, String) {
        if target == "/proxy/network/api/s/default/stat/device-basic" {
            return ("404 Not Found", "{}".to_owned());
        }
        unmarked_gateway_reply(target)
    }

    /// A console that refuses or lacks `stat/device-basic` still lists its
    /// devices: the site only has no gateway.
    #[tokio::test]
    async fn a_device_basic_list_that_cannot_be_read_leaves_the_devices() -> Result<()> {
        for responder in [refused_basic_reply, missing_basic_reply] {
            let certified = Certified::new()?;
            let (base, _seen) = fake_console_with(&certified, "the-key", responder).await?;
            let console =
                Console::new(api(&base)?, Arc::new(Pin::default())).map_err(|f| anyhow!("{f}"))?;
            let site = ChosenSite {
                id: SITE.to_owned(),
                internal_reference: "default".to_owned(),
            };
            let devices = console
                .devices(&key("the-key")?, &site, None)
                .await
                .map_err(|f| anyhow!("{f}"))?;
            assert_eq!(devices.gateway, None);
            assert_eq!((devices.online, devices.total), (1, 1));
        }
        Ok(())
    }

    /// A known gateway gone from the list, as when it is replaced, is looked
    /// up again.
    #[tokio::test]
    async fn a_known_gateway_gone_from_the_list_is_looked_up_again() -> Result<()> {
        let certified = Certified::new()?;
        let (base, mut seen) =
            fake_console_with(&certified, "the-key", unmarked_gateway_reply).await?;
        let console =
            Console::new(api(&base)?, Arc::new(Pin::default())).map_err(|f| anyhow!("{f}"))?;
        let site = ChosenSite {
            id: SITE.to_owned(),
            internal_reference: "default".to_owned(),
        };
        let devices = console
            .devices(
                &key("the-key")?,
                &site,
                Some("1a2b3c4d-0000-4000-8000-0000000000ff"),
            )
            .await
            .map_err(|f| anyhow!("{f}"))?;
        assert_eq!(
            devices.gateway.map(|gateway| gateway.id),
            Some(GATEWAY.to_owned())
        );
        let mut targets = Vec::new();
        while let Ok(request) = seen.try_recv() {
            targets.push(request.target);
        }
        assert_eq!(
            targets.last().map(String::as_str),
            Some("/proxy/network/api/s/default/stat/device-basic")
        );
        Ok(())
    }
}
