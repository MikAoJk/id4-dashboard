use super::telemetry::{self, Telemetry};
use axum::http::{HeaderValue, StatusCode};
use chrono::{DateTime, Utc};
use reqwest::{Client, Response, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::time::Duration;
use uuid::Uuid;

pub const BASE: &str = "https://www.volkswagen.no";
pub const VEHICLES_PATH: &str = "/app/authproxy/vw-no/proxy/v2/users/me/relations";
pub const CONNECT_PATH: &str = "/app/authproxy/vwag-weconnect/proxy/";
pub const LOGIN_URL: &str = "https://www.volkswagen.no/app/authproxy/login?fag=vw-no,vwag-weconnect&scope-vw-no=profile,address,phone,carConfigurations,dealers,cars,vin,profession&scope-vwag-weconnect=openid,mbb&prompt-vwag-weconnect=none&redirectUrl=https://www.volkswagen.no/no/min-volkswagen/myvolkswagen.html&sessionTimeout=1800&ui_locales=no-NO%20no";
pub const MYVOLKSWAGEN_PATH: &str = "/no/min-volkswagen/myvolkswagen.html";
const MAX_RESPONSE: usize = 10 * 1024 * 1024;

pub struct Portal {
    client: Client,
    base: String,
}

#[derive(Clone, Debug)]
pub struct PortalError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: &'static str,
    pub retry_after: Option<u64>,
}

impl PortalError {
    pub fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
            retry_after: None,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Snapshot {
    pub state: &'static str,
    pub message: &'static str,
    pub vehicles: Vec<Vehicle>,
    pub selected_vin: Option<String>,
    pub telemetry: Option<Telemetry>,
    pub report: Option<Report>,
    pub report_message: Option<&'static str>,
    #[serde(skip)]
    pub refresh_after: Option<u64>,
}

impl Snapshot {
    pub fn message(state: &'static str, message: &'static str) -> Self {
        Self {
            state,
            message,
            vehicles: Vec::new(),
            selected_vin: None,
            telemetry: None,
            report: None,
            report_message: None,
            refresh_after: None,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Vehicle {
    pub vin: String,
    pub name: String,
}

#[derive(Clone, Serialize)]
pub struct Report {
    pub vin: String,
    pub warnings: Map<String, Value>,
    pub maintenance: Map<String, Value>,
}

#[derive(Deserialize)]
struct Relations {
    relations: Vec<Relation>,
    #[serde(rename = "isCompleteResponse")]
    complete: Option<bool>,
}

#[derive(Deserialize)]
struct Relation {
    #[serde(rename = "vehicleNickname")]
    nickname: Option<String>,
    vehicle: LinkedVehicle,
}

#[derive(Deserialize)]
struct LinkedVehicle {
    vin: String,
    #[serde(rename = "modBackend")]
    backend: String,
}

#[derive(Deserialize)]
struct Data {
    data: Map<String, Value>,
}

fn protocol_error() -> PortalError {
    PortalError::new(
        StatusCode::BAD_GATEWAY,
        "unexpected_response",
        "VW Connect returnerte et uventet dataformat. Integrasjonen kan trenge en oppdatering.",
    )
}

fn auth_required() -> PortalError {
    PortalError::new(
        StatusCode::UNAUTHORIZED,
        "auth_required",
        "Trykk Logg inn hos Volkswagen for å fornye innloggingen i norske myVolkswagen.",
    )
}

fn csrf_token(cookie: &HeaderValue) -> Result<HeaderValue, PortalError> {
    let mut tokens = cookie
        .to_str()
        .map_err(|_| auth_required())?
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| *name == "csrf_token")
        .map(|(_, value)| value);
    let value = tokens.next().filter(|value| !value.is_empty());
    if tokens.next().is_some() {
        return Err(auth_required());
    }
    let mut token =
        HeaderValue::from_str(value.ok_or_else(auth_required)?).map_err(|_| auth_required())?;
    token.set_sensitive(true);
    Ok(token)
}

fn rejection_hint(bytes: &[u8]) -> &'static str {
    let body = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    for (needle, hint) in [
        (
            "request header or cookie too large",
            "request headers or cookies exceed the website's size limit",
        ),
        ("traceid", "response mentions the request trace ID"),
        ("csrf", "response mentions CSRF validation"),
        ("user-agent", "response mentions the user agent"),
        ("user-id", "response mentions the user ID header"),
        ("cookie", "response mentions cookies"),
        ("session", "response mentions session validation"),
    ] {
        if body.contains(needle) {
            return hint;
        }
    }
    "no recognized rejection reason"
}

pub fn valid_vin(vin: &str) -> bool {
    vin.len() == 17
        && vin.bytes().all(|byte| {
            byte.is_ascii_digit() || (byte.is_ascii_uppercase() && !b"IOQ".contains(&byte))
        })
}

fn backend(value: &str) -> Result<String, PortalError> {
    value
        .split('_')
        .next()
        .filter(|prefix| {
            !prefix.is_empty()
                && prefix.len() <= 32
                && prefix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .map(str::to_ascii_lowercase)
        .ok_or_else(protocol_error)
}

impl Portal {
    pub fn new() -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .user_agent("id4-dashboard/0.1")
                .build()?,
            base: BASE.to_owned(),
        })
    }

    #[cfg(test)]
    pub fn fixture(base: String) -> Self {
        Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap(),
            base,
        }
    }

    async fn json<T: DeserializeOwned>(
        &self,
        path: &str,
        cookie: &HeaderValue,
    ) -> Result<T, PortalError> {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .header(header::COOKIE, cookie.clone())
            .header("x-csrf-token", csrf_token(cookie)?)
            .header("user-id", "__userId__")
            .header("traceId", Uuid::new_v4().simple().to_string())
            .header(header::ACCEPT, "application/json")
            .header(header::ACCEPT_LANGUAGE, "nb-NO")
            .header(header::REFERER, format!("{}{MYVOLKSWAGEN_PATH}", self.base))
            .send()
            .await
            .map_err(|_| {
                PortalError::new(
                    StatusCode::BAD_GATEWAY,
                    "connection_error",
                    "Kunne ikke kontakte VW Connect. Kontroller nettet og prøv igjen senere.",
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            eprintln!(
                "VW Connect website request failed: HTTP {status} ({:?}).",
                response.version()
            );
        }
        if status.is_redirection()
            || matches!(
                status,
                StatusCode::UNAUTHORIZED | StatusCode::PRECONDITION_REQUIRED
            )
        {
            return Err(auth_required());
        }
        if status == StatusCode::FORBIDDEN {
            return Err(PortalError::new(
                status,
                "access_denied",
                "VW Connect ga ikke tilgang. Kontroller biltilknytning, hovedbruker og samtykker i myVolkswagen.",
            ));
        }
        if status == StatusCode::PRECONDITION_FAILED {
            return Err(PortalError::new(
                status,
                "service_unavailable",
                "Denne VW Connect-tjenesten er ikke tilgjengelig for bilen eller abonnementet.",
            ));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            let mut error = PortalError::new(
                status,
                "rate_limited",
                "VW Connect ber oss vente. Prøv igjen etter ventetiden.",
            );
            error.retry_after = retry_after(&response);
            return Err(error);
        }
        if matches!(status, StatusCode::NOT_FOUND | StatusCode::NO_CONTENT) {
            return Err(PortalError::new(
                StatusCode::NOT_FOUND,
                "data_unavailable",
                "VW Connect har ingen tilgjengelige data for denne tjenesten.",
            ));
        }
        if !status.is_success() {
            if status == StatusCode::BAD_REQUEST {
                let bytes = limited_body(response).await?;
                eprintln!(
                    "VW Connect request rejected: {}; cookie header size: {} bytes.",
                    rejection_hint(&bytes),
                    cookie.as_bytes().len()
                );
            }
            return Err(PortalError::new(
                StatusCode::BAD_GATEWAY,
                "connect_error",
                "VW Connect kunne ikke levere dataene. Prøv igjen senere.",
            ));
        }
        let bytes = limited_body(response).await?;
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'<') {
            return Err(auth_required());
        }
        serde_json::from_slice(&bytes).map_err(|_| protocol_error())
    }

    async fn vehicles(&self, cookie: &HeaderValue) -> Result<Vec<Relation>, PortalError> {
        let reply: Relations = self
            .json(
                &format!("{VEHICLES_PATH}?resourceHost=myvw-vum-prod"),
                cookie,
            )
            .await?;
        if reply.complete == Some(false)
            || reply
                .relations
                .iter()
                .any(|relation| !valid_vin(&relation.vehicle.vin))
        {
            return Err(protocol_error());
        }
        Ok(reply.relations)
    }

    pub async fn validate_session(&self, cookie: &HeaderValue) -> Result<(), PortalError> {
        self.vehicles(cookie).await.map(|_| ())
    }

    async fn data(
        &self,
        path: &str,
        cookie: &HeaderValue,
    ) -> Result<Map<String, Value>, PortalError> {
        let reply: Data = self.json(path, cookie).await?;
        if reply.data.is_empty() {
            return Err(protocol_error());
        }
        Ok(reply.data)
    }

    pub async fn snapshot(
        &self,
        cookie: &HeaderValue,
        selected: Option<&str>,
    ) -> Result<Snapshot, PortalError> {
        let relations = self.vehicles(cookie).await?;
        let mut snapshot = Snapshot::message("ready", "Bildata er hentet fra norske VW Connect.");
        for relation in &relations {
            if !snapshot
                .vehicles
                .iter()
                .any(|vehicle| vehicle.vin == relation.vehicle.vin)
            {
                snapshot.vehicles.push(Vehicle {
                    vin: relation.vehicle.vin.clone(),
                    name: relation
                        .nickname
                        .as_ref()
                        .filter(|name| !name.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| "Volkswagen".to_owned()),
                });
            }
        }
        if snapshot.vehicles.is_empty() {
            snapshot.state = "no_vehicles";
            snapshot.message = "Ingen biler er knyttet til denne myVolkswagen-kontoen. Kontroller biltilknytning og samtykker.";
            return Ok(snapshot);
        }
        let vin = match selected {
            Some(vin) if snapshot.vehicles.iter().any(|vehicle| vehicle.vin == vin) => vin,
            Some(_) => {
                return Err(PortalError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_selection",
                    "Den valgte bilen finnes ikke i denne myVolkswagen-kontoen.",
                ));
            }
            None if snapshot.vehicles.len() == 1 => &snapshot.vehicles[0].vin,
            None => {
                snapshot.state = "choose_vehicle";
                snapshot.message = "Fant flere biler. Velg hvilken bil dashboardet skal vise.";
                return Ok(snapshot);
            }
        };
        let relation = relations
            .iter()
            .find(|relation| relation.vehicle.vin == vin)
            .ok_or_else(protocol_error)?;
        let backend = backend(&relation.vehicle.backend)?;
        let paths = ["charging/status", "maintenance/status", "warninglights/last"].map(|endpoint| {
            format!(
                "{CONNECT_PATH}vehicles/{vin}/{endpoint}?gdc=myvw-{backend}-prod&resourceHost=myvw-vcf-prod"
            )
        });
        let (charging, maintenance, warnings) = tokio::join!(
            self.data(&paths[0], cookie),
            self.data(&paths[1], cookie),
            self.data(&paths[2], cookie),
        );
        let mut sections = [None, None, None];
        let mut first_error = None;
        let mut retry_soon = false;
        for (index, (name, result)) in [
            ("charging", charging),
            ("maintenance", maintenance),
            ("warnings", warnings),
        ]
        .into_iter()
        .enumerate()
        {
            let result = result.and_then(|data| {
                if index == 2 && !data.get("warningLights").is_some_and(Value::is_array) {
                    return Err(protocol_error());
                }
                Ok(data)
            });
            match result {
                Ok(data) => sections[index] = Some(data),
                Err(error) => {
                    eprintln!("VW Connect {name} fetch failed: {}", error.code);
                    if matches!(error.code, "auth_required" | "rate_limited") {
                        return Err(error);
                    }
                    if index > 0 && snapshot.report_message.is_none() {
                        snapshot.report_message = Some(error.message);
                    }
                    retry_soon |= error.status.is_server_error();
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if sections.iter().all(Option::is_none) {
            return Err(first_error.unwrap_or_else(protocol_error));
        }
        let [charging, maintenance, warnings] = sections;
        let telemetry =
            telemetry::parse(charging.as_ref(), maintenance.as_ref(), warnings.as_ref());
        if first_error.is_some() {
            snapshot.state = "partial_data";
            snapshot.refresh_after = retry_soon.then_some(60);
            snapshot.message =
                "Deler av VW Connect-dataene er utilgjengelige. Tilgjengelige målinger vises.";
        } else if !telemetry.has_data() {
            snapshot.state = "unsupported_data";
            snapshot.message = "VW Connect leverte ingen støttede kjøretøymålinger. Helserapporten vises hvis den er tilgjengelig.";
        }
        snapshot.selected_vin = Some(vin.to_owned());
        snapshot.telemetry = Some(telemetry);
        if let (Some(warnings), Some(maintenance)) = (warnings, maintenance) {
            snapshot.report = Some(Report {
                vin: vin.to_owned(),
                warnings,
                maintenance,
            });
        }
        Ok(snapshot)
    }
}

fn retry_after(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value.parse::<u64>().ok().or_else(|| {
                DateTime::parse_from_rfc2822(value)
                    .ok()
                    .map(|date| (date.with_timezone(&Utc) - Utc::now()).num_seconds().max(0) as u64)
            })
        })
}

async fn limited_body(mut response: Response) -> Result<Vec<u8>, PortalError> {
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE as u64)
    {
        return Err(protocol_error());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| protocol_error())? {
        if bytes.len() + chunk.len() > MAX_RESPONSE {
            return Err(protocol_error());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Request, response::IntoResponse};
    use serde_json::json;
    use std::{
        collections::{HashMap, HashSet},
        sync::{Arc, Mutex},
    };

    const VIN: &str = "WVWZZZE2ZNE000001";
    const OTHER_VIN: &str = "WVWZZZE2ZNE000002";

    fn cookie() -> HeaderValue {
        crate::parse_cookie("session=fixture; csrf_token=token==").unwrap()
    }

    fn fixture_reply(request: &Request) -> Value {
        if request.uri().path() == VEHICLES_PATH {
            assert_eq!(request.uri().query(), Some("resourceHost=myvw-vum-prod"));
            return json!({
                "relations": [{"vehicleNickname": "Testbil", "vehicle": {"vin": VIN, "modBackend": "WCAR"}}],
                "isCompleteResponse": true
            });
        }
        assert!(
            request
                .uri()
                .path()
                .starts_with(&format!("{CONNECT_PATH}vehicles/{VIN}/"))
        );
        assert_eq!(
            request.uri().query(),
            Some("gdc=myvw-wcar-prod&resourceHost=myvw-vcf-prod")
        );
        if request.uri().path().ends_with("/charging/status") {
            json!({"data": {
                "batteryStatus": {"currentSOC_pct": 72, "cruisingRangeElectric_km": 310, "carCapturedTimestamp": "2026-11-27T12:00:00Z"},
                "chargingStatus": {"chargingState": "charging", "chargePower_kW": 7.2, "remainingChargingTimeToComplete_min": 30, "carCapturedTimestamp": "2026-11-27T12:01:00Z"}
            }})
        } else if request.uri().path().ends_with("/maintenance/status") {
            json!({"data": {"mileage_km": 12340, "inspectionDue_days": 180, "inspectionDue_km": null, "oilServiceDue_days": null, "carCapturedTimestamp": "2026-11-27T11:00:00Z"}})
        } else {
            assert!(request.uri().path().ends_with("/warninglights/last"));
            json!({"data": {"warningLights": [], "mileage_km": 12345, "carCapturedTimestamp": "2026-11-27T12:00:00Z", "manufacturerDetail": {"preserved": true}}})
        }
    }

    async fn serve(fixture: Router) -> (Portal, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let portal = Portal::fixture(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async { axum::serve(listener, fixture).await.unwrap() });
        (portal, server)
    }

    #[test]
    fn one_norwegian_login_covers_both_website_authentication_groups() {
        let url = reqwest::Url::parse(LOGIN_URL).unwrap();
        assert_eq!(url.origin().ascii_serialization(), BASE);
        assert_eq!(url.host_str(), Some("www.volkswagen.no"));
        let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["fag"], "vw-no,vwag-weconnect");
        assert_eq!(query["scope-vwag-weconnect"], "openid,mbb");
        assert!(query.contains_key("scope-vw-no"));
        assert_eq!(query["ui_locales"], "no-NO no");
        assert_eq!(query["redirectUrl"], format!("{BASE}{MYVOLKSWAGEN_PATH}"));
        assert!(!query.contains_key("scope-vw-de"));
        assert!(valid_vin(VIN));
        assert!(!valid_vin("../not-a-vehicle"));
        assert_eq!(backend("MBB_ODP").unwrap(), "mbb");
        assert!(backend("../wcar").is_err());
        assert!(backend("").is_err());
    }

    #[test]
    fn csrf_is_required_unambiguous_and_sensitive_and_diagnostics_are_redacted() {
        let token = csrf_token(&cookie()).unwrap();
        assert_eq!(token, "token==");
        assert!(token.is_sensitive());
        for value in ["session=x", "csrf_token=", "csrf_token=one; csrf_token=two"] {
            assert!(csrf_token(&crate::parse_cookie(value).unwrap()).is_err());
        }
        assert_eq!(
            rejection_hint(b"Missing traceId; private-token"),
            "response mentions the request trace ID"
        );
        assert_eq!(
            rejection_hint(b"private-upstream-body"),
            "no recognized rejection reason"
        );
    }

    #[tokio::test]
    async fn one_website_session_fetches_vehicle_data_and_the_actual_health_report() {
        let trace_ids = Arc::new(Mutex::new(HashSet::new()));
        let observed = trace_ids.clone();
        let fixture = Router::new().fallback(move |request: Request| {
            assert_eq!(request.method(), "GET");
            assert_eq!(
                request.headers()[header::COOKIE],
                "session=fixture; csrf_token=token=="
            );
            assert_eq!(request.headers()["x-csrf-token"], "token==");
            assert_eq!(request.headers()["user-id"], "__userId__");
            assert_eq!(request.headers()[header::ACCEPT_LANGUAGE], "nb-NO");
            assert!(
                request.headers()[header::REFERER]
                    .to_str()
                    .unwrap()
                    .ends_with(MYVOLKSWAGEN_PATH)
            );
            let trace_id = request.headers()["traceId"].to_str().unwrap();
            assert_eq!(trace_id.len(), 32);
            let trace_id = Uuid::try_parse(trace_id).unwrap();
            assert_eq!(trace_id.get_version(), Some(uuid::Version::Random));
            assert!(observed.lock().unwrap().insert(trace_id));
            let reply = fixture_reply(&request);
            async move { Json(reply) }
        });
        let (portal, server) = serve(fixture).await;
        let snapshot = portal.snapshot(&cookie(), None).await.unwrap();
        assert_eq!(snapshot.state, "ready");
        assert_eq!(snapshot.selected_vin.as_deref(), Some(VIN));
        assert_eq!(snapshot.vehicles[0].name, "Testbil");
        let telemetry = snapshot.telemetry.unwrap();
        assert_eq!(telemetry.battery.unwrap().value, 72.0);
        assert_eq!(telemetry.remaining_seconds.unwrap().value, 1800.0);
        assert_eq!(telemetry.odometer_km.unwrap().value, 12345.0);
        assert!(telemetry.locked.is_none());
        let report = snapshot.report.unwrap();
        assert_eq!(report.vin, VIN);
        assert_eq!(report.warnings["warningLights"], json!([]));
        assert_eq!(
            report.warnings["manufacturerDetail"],
            json!({"preserved": true})
        );
        assert_eq!(
            report.maintenance["carCapturedTimestamp"],
            "2026-11-27T11:00:00Z"
        );
        assert_eq!(trace_ids.lock().unwrap().len(), 4);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("session=fixture")
        );
        server.abort();
    }

    #[tokio::test]
    async fn fleet_selection_requires_a_linked_vehicle_and_rejects_incomplete_responses() {
        for (reply, selected, expected) in [
            (json!({"relations": []}), None, "no_vehicles"),
            (
                json!({"relations": [
                    {"vehicle": {"vin": VIN, "modBackend": "WCAR"}},
                    {"vehicle": {"vin": OTHER_VIN, "modBackend": "MBB_ODP"}}
                ]}),
                None,
                "choose_vehicle",
            ),
            (json!({"relations": []}), Some(VIN), "no_vehicles"),
        ] {
            let fixture = Router::new().route(
                VEHICLES_PATH,
                axum::routing::get(move || {
                    let reply = reply.clone();
                    async { Json(reply) }
                }),
            );
            let (portal, server) = serve(fixture).await;
            assert_eq!(
                portal.snapshot(&cookie(), selected).await.unwrap().state,
                expected
            );
            server.abort();
        }
        for reply in [
            json!({}),
            json!({"relations": [], "isCompleteResponse": false}),
            json!({"relations": [{"vehicle": {"vin": "../invalid", "modBackend": "WCAR"}}]}),
        ] {
            let fixture = Router::new().fallback(move || {
                let reply = reply.clone();
                async { Json(reply) }
            });
            let (portal, server) = serve(fixture).await;
            assert_eq!(
                portal.validate_session(&cookie()).await.unwrap_err().code,
                "unexpected_response"
            );
            server.abort();
        }
        let (portal, server) = serve(
            Router::new().fallback(|request: Request| async move { Json(fixture_reply(&request)) }),
        )
        .await;
        assert_eq!(
            portal
                .snapshot(&cookie(), Some(OTHER_VIN))
                .await
                .err()
                .unwrap()
                .code,
            "invalid_selection"
        );
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_or_malformed_report_never_becomes_a_healthy_report() {
        for warnings in [
            json!({}),
            json!({"data": {}}),
            json!({"data": {"warningLights": null}}),
            json!({"data": {"warningLights": "none"}}),
        ] {
            let fixture = Router::new().fallback(move |request: Request| {
                let reply = if request.uri().path().ends_with("/warninglights/last") {
                    warnings.clone()
                } else {
                    fixture_reply(&request)
                };
                async { Json(reply) }
            });
            let (portal, server) = serve(fixture).await;
            let snapshot = portal.snapshot(&cookie(), None).await.unwrap();
            assert_eq!(snapshot.state, "partial_data");
            assert!(snapshot.report.is_none());
            assert!(snapshot.report_message.is_some());
            assert_eq!(snapshot.refresh_after, Some(60));
            assert_eq!(snapshot.telemetry.unwrap().battery.unwrap().value, 72.0);
            server.abort();
        }
    }

    #[tokio::test]
    async fn optional_charging_failure_preserves_report_but_auth_and_rate_limits_apply_to_everything()
     {
        for (status, expected) in [
            (StatusCode::PRECONDITION_FAILED, "partial_data"),
            (StatusCode::FORBIDDEN, "partial_data"),
            (StatusCode::UNAUTHORIZED, "auth_required"),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
        ] {
            let fixture = Router::new().fallback(move |request: Request| async move {
                if request.uri().path().ends_with("/charging/status") {
                    (
                        status,
                        [(header::RETRY_AFTER, "1800")],
                        "private-upstream-body",
                    )
                        .into_response()
                } else {
                    Json(fixture_reply(&request)).into_response()
                }
            });
            let (portal, server) = serve(fixture).await;
            match portal.snapshot(&cookie(), None).await {
                Ok(snapshot) => {
                    assert_eq!(snapshot.state, expected);
                    assert!(snapshot.report.is_some());
                    assert!(snapshot.telemetry.unwrap().battery.is_none());
                }
                Err(error) => {
                    assert_eq!(error.code, expected);
                    assert!(!error.message.contains("private-upstream-body"));
                    if status == StatusCode::TOO_MANY_REQUESTS {
                        assert_eq!(error.retry_after, Some(1800));
                    }
                }
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn upstream_failures_do_not_forward_private_bodies_or_redirects() {
        for (status, expected) in [
            (StatusCode::BAD_REQUEST, "connect_error"),
            (StatusCode::UNAUTHORIZED, "auth_required"),
            (StatusCode::FOUND, "auth_required"),
            (StatusCode::FORBIDDEN, "access_denied"),
            (StatusCode::PRECONDITION_FAILED, "service_unavailable"),
            (StatusCode::NOT_FOUND, "data_unavailable"),
            (StatusCode::NO_CONTENT, "data_unavailable"),
            (StatusCode::INTERNAL_SERVER_ERROR, "connect_error"),
            (StatusCode::OK, "unexpected_response"),
        ] {
            let fixture = Router::new().fallback(move || async move {
                (
                    status,
                    [(header::LOCATION, "https://example.com/private")],
                    "private-upstream-body",
                )
            });
            let (portal, server) = serve(fixture).await;
            let error = portal.validate_session(&cookie()).await.unwrap_err();
            assert_eq!(error.code, expected);
            assert!(!error.message.contains("private-upstream-body"));
            assert!(!error.message.contains("session=fixture"));
            server.abort();
        }
    }
}
