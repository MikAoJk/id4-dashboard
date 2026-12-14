"use strict";

const byId = (id) => document.getElementById(id);
const numberFormat = new Intl.NumberFormat("nb-NO", { maximumFractionDigits: 1 });
const timeFormat = new Intl.DateTimeFormat("nb-NO", {
  day: "2-digit",
  month: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
});
const relativeTimeFormat = new Intl.RelativeTimeFormat("nb-NO", { numeric: "always" });
const futureToleranceMs = 5 * 60 * 1000;
const refreshIntervalMs = 10 * 60 * 1000;
const titles = {
  not_configured: "Klar for \u00e5 koble til bilen",
  ready: "Datatilgang bekreftet",
  choose_vehicle: "Velg bilen din",
  no_vehicles: "API-et leverte ingen biler",
  partial_data: "Bare deler av bildataene er tilgjengelige",
  unsupported_data: "VW Connect mangler st\u00f8ttede m\u00e5linger",
  auth_required: "Forny innloggingen hos Volkswagen",
  invalid_session: "Forny innloggingen hos Volkswagen",
  rate_limited: "Volkswagen ber oss vente",
  unsafe_session_file: "Beskytt den lokale \u00f8ktfilen",
  session_file_error: "Kontroller VW-\u00f8ktlagringen",
};
const chargingStates = {
  CHARGE_STATE_NOT_READY_FOR_CHARGING: "Ikke klar for lading",
  CHARGE_STATE_READY_FOR_CHARGING: "Klar for lading",
  CHARGE_STATE_CHARGING_HV_BATTERY: "Lader",
  CHARGE_STATE_DISCHARGING: "Leverer str\u00f8m",
  CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_NOT_CONSERVATION_CHARGING: "Ladem\u00e5l n\u00e5dd",
  CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_CONSERVATION: "Ladem\u00e5l n\u00e5dd",
  CHARGE_STATE_CONSERVATION_CHARGING: "Vedlikeholdslading",
};
let selectedVin = "";
let loading = false;
let authenticating = false;
let loginRequired = false;
let loginChecking = false;
let loginTimer;
let dashboardRequest = null;
let refreshTimer;
let nextRefreshAt = 0;
let lastSnapshot = null;

function updateControls() {
  byId("login").hidden = !loginRequired;
  byId("login").disabled = authenticating || loginChecking;
  byId("login").textContent = authenticating
    ? "Venter p\u00e5 innlogging \u2026" : "Logg inn hos Volkswagen";
  byId("vehicle").disabled = loading || authenticating;
  const refreshStatus = byId("refresh-status");
  refreshStatus.hidden = !loading;
  refreshStatus.textContent = loading ? "Henter bildata \u2026" : "";
}

function scheduleRefresh() {
  clearTimeout(refreshTimer);
  refreshTimer = setTimeout(async () => {
    try {
      if (!document.hidden) await sync();
    } finally {
      scheduleRefresh();
    }
  }, refreshIntervalMs);
}

function stopDashboardRequest() {
  if (dashboardRequest) dashboardRequest.abort();
  dashboardRequest = null;
  loading = false;
}

function showLoginStatus(message, tone, id = "login-status") {
  const element = byId(id);
  element.hidden = !message;
  element.textContent = message;
  element.dataset.tone = tone;
}

async function fetchLoginStatus(path, start) {
  const response = await fetch(path, {
    method: start ? "POST" : "GET",
    cache: "no-store",
    credentials: "omit",
    headers: { Accept: "application/json" },
  });
  if (!response.ok) throw new Error(`Login status HTTP ${response.status}`);
  const body = await response.json();
  if (!body || !["idle", "running", "ready", "failed", "cancelled"].includes(body.state) ||
      typeof body.message !== "string") {
    throw new Error("Unexpected login response");
  }
  return body;
}

async function checkLogin(start = false) {
  if (loginChecking) return;
  loginChecking = true;
  clearTimeout(loginTimer);
  if (start) {
    authenticating = true;
    stopDashboardRequest();
    showLoginStatus("\u00c5pner innloggingsvinduet hos Volkswagen \u2026", "neutral");
  }
  updateControls();
  try {
    const body = await fetchLoginStatus("/api/login", start);
    const wasAuthenticating = authenticating;
    authenticating = body.state === "running";
    if (authenticating) {
      loginRequired = true;
      stopDashboardRequest();
    }
    showLoginStatus(body.message,
      body.state === "failed" ? "error" : body.state === "ready" ? "success" : "neutral");
    updateControls();
    if (authenticating) {
      loginTimer = setTimeout(() => checkLogin(), 1500);
    } else if (body.state === "ready" && wasAuthenticating) {
      loginRequired = false;
      selectedVin = "";
      load();
    }
  } catch (error) {
    if (start) authenticating = false;
    showLoginStatus(
      "Kunne ikke kontakte innloggingen. Kontroller at den lokale serveren kj\u00f8rer. Pr\u00f8ver \u00e5 lese status igjen.",
      "error",
    );
    loginTimer = setTimeout(() => checkLogin(), 5000);
    console.error("Could not check VW sign-in:", error.message);
  } finally {
    loginChecking = false;
    updateControls();
  }
}

function formatTime(value) {
  if (!value) return "\u2014";
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? "Ukjent tidspunkt" : timeFormat.format(date);
}

function formatFetchAge(time) {
  const minutes = Math.max(0, Math.floor((Date.now() - time) / 60_000));
  if (minutes === 0) return "nettopp";
  if (minutes < 60) return relativeTimeFormat.format(-minutes, "minute");
  if (minutes < 24 * 60) {
    return relativeTimeFormat.format(-Math.floor(minutes / 60), "hour");
  }
  return relativeTimeFormat.format(-Math.floor(minutes / (24 * 60)), "day");
}

function metricNumber(reading) {
  return reading && Number.isFinite(reading.value)
    ? numberFormat.format(reading.value)
    : "\u2014";
}

function duration(reading) {
  if (!reading || !Number.isFinite(reading.value)) return "\u2014";
  const minutes = Math.ceil(reading.value / 60);
  const hours = Math.floor(minutes / 60);
  return hours ? `${hours} t ${minutes % 60} min` : `${minutes} min`;
}

function showNotice(title, message, tone) {
  byId("status-title").textContent = title;
  byId("status-message").textContent = message;
  byId("notice").dataset.tone = tone;
  byId("notice").hidden = tone === "success";
}

function renderReadingTime(element, reading) {
  element.hidden = false;
  element.dataset.stale = "false";
  if (!reading) {
    element.textContent = "Ingen m\u00e5ling";
    return;
  }
  const captured = reading.recorded_at ? new Date(reading.recorded_at).getTime() : NaN;
  if (!Number.isFinite(captured)) {
    element.hidden = true;
    element.textContent = "";
    return;
  }
  const age = Date.now() - captured;
  const old = age > 30 * 60 * 1000;
  const future = age < -futureToleranceMs;
  element.dataset.stale = String(old || future);
  element.textContent = `${old ? "Eldre m\u00e5ling" : "M\u00e5lt"} ${formatTime(reading.recorded_at)}`;
  if (future) element.textContent = "Tidspunkt ligger frem i tid";
}

function serviceCondition(data, prefix) {
  let provided = false;
  let invalid = false;
  let due = false;
  for (const [suffix, maximum] of [["_days", 36_500], ["_km", 2_000_000]]) {
    const value = data[`${prefix}${suffix}`];
    if (value === null || value === undefined) continue;
    provided = true;
    if (!Number.isFinite(value) || !Number.isInteger(value) ||
        Math.abs(value) > maximum || value === 65535) {
      invalid = true;
      continue;
    }
    if (value < 0) return "overdue";
    if (value === 0) due = true;
  }
  return due ? "due" : invalid ? "unknown" : provided ? "good" : "unavailable";
}

function healthSummary(report) {
  const lights = report?.warnings?.warningLights;
  if (!Array.isArray(lights) || !report.maintenance ||
      typeof report.maintenance !== "object" || Array.isArray(report.maintenance)) {
    return { state: "unknown", text: "Ukjent" };
  }
  const inspection = serviceCondition(report.maintenance, "inspectionDue");
  const oilService = serviceCondition(report.maintenance, "oilServiceDue");
  const reasons = [];
  let unknownLights = 0;
  for (const light of lights) {
    const text = typeof light?.text === "string" ? light.text.trim() : "";
    if (text) reasons.push(text);
    else unknownLights++;
  }
  if (unknownLights) {
    const count = unknownLights === 1 ? "\u00c9n varsellampe" : `${unknownLights} varsellamper`;
    reasons.push(`${count} rapportert \u2013 sjekk instrumentpanelet`);
  }
  for (const [label, status] of [["Inspeksjon", inspection], ["Oljeservice", oilService]]) {
    if (status === "overdue") reasons.push(`${label} er p\u00e5 overtid`);
    else if (status === "due") reasons.push(`${label} er forfalt`);
  }
  if (reasons.length) {
    const text = reasons.map(reason => /[.!?\u2026]$/.test(reason) ? reason : `${reason}.`).join(" ");
    return { state: "attention", text };
  }
  return inspection === "good" && oilService !== "unknown"
    ? { state: "good", text: "Alt ser bra ut" }
    : { state: "unknown", text: "Ukjent" };
}

function renderHealthReport(report, checkedAt, message = "Helserapporten er ikke tilgjengelig.") {
  const { state: condition, text } = healthSummary(report);
  const summary = byId("health-summary");
  summary.dataset.state = condition;
  summary.textContent = text;
  byId("health-status").hidden = !!report && condition !== "unknown";
  if (report && condition === "unknown") {
    byId("health-status").textContent = "Rapporten gir ikke nok gyldige data til \u00e5 bekrefte status.";
  } else if (!report) {
    byId("health-status").textContent = message;
  }
  byId("health-report-content").hidden = !report;
  const time = byId("health-reading-time");
  time.textContent = "";
  time.title = "";
  time.dataset.stale = "false";
  if (!report) return;
  const captured = [
    report.warnings.carCapturedTimestamp,
    report.maintenance.carCapturedTimestamp,
  ].map(value => typeof value === "string" ? new Date(value).getTime() : NaN);
  if (captured.every(Number.isFinite)) {
    const future = Math.max(...captured) > Date.now() + futureToleranceMs;
    const timestamp = new Date(future ? Math.max(...captured) : Math.min(...captured)).toISOString();
    renderReadingTime(time, { recorded_at: timestamp });
    if (!future) {
      time.textContent = `M\u00e5lt ${formatTime(timestamp)}` +
        (time.dataset.stale === "true" ? " (eldre data)" : "");
    }
  } else {
    time.textContent = "M\u00e5letidspunkt mangler";
  }
  const fetchedAt = checkedAt ? new Date(checkedAt).getTime() : NaN;
  time.title = "Sist rapporterte status, ikke en sanntidskontroll av bilen." +
    (Number.isFinite(fetchedAt) ? ` Rapport hentet ${formatFetchAge(fetchedAt)}.` : "");
}

function renderTelemetry(telemetry, checkedAt) {
  const data = telemetry || {};
  const fetchedAt = checkedAt ? new Date(checkedAt).getTime() : NaN;
  const freshness = byId("data-freshness");
  freshness.hidden = !telemetry || !Number.isFinite(fetchedAt);
  freshness.textContent = freshness.hidden ? "" : `Data hentet ${formatFetchAge(fetchedAt)}`;
  const meter = byId("battery-level");
  const charge = data.battery?.value;
  const hasCharge = Number.isFinite(charge) && charge >= meter.min && charge <= meter.max;
  if (hasCharge) {
    meter.value = charge;
  } else {
    meter.removeAttribute("value");
  }
  byId("battery-percent").textContent = hasCharge ? `${numberFormat.format(charge)} %` : "";
  byId("battery-bar").hidden = !hasCharge;
  byId("range-value").textContent = metricNumber(data.range_km);
  byId("power-value").textContent = metricNumber(data.charge_power_kw);
  byId("odometer-value").textContent = metricNumber(data.odometer_km);
  byId("remaining-value").textContent = duration(data.remaining_seconds);
  const state = data.charging_state && data.charging_state.value;
  const charging = state === "CHARGE_STATE_CHARGING_HV_BATTERY"
    || state === "CHARGE_STATE_CONSERVATION_CHARGING";
  for (const element of document.querySelectorAll("[data-charging-only]")) {
    element.hidden = !charging;
  }
  byId("charging-value").textContent = Object.hasOwn(chargingStates, state)
    ? chargingStates[state]
    : "Ikke oppgitt";
  for (const element of document.querySelectorAll("[data-time-for]")) {
    const metric = element.dataset.timeFor;
    renderReadingTime(element, metric === "battery" && !hasCharge ? null : data[metric]);
  }
}

function render(body, ok) {
  loginRequired = ["not_configured", "auth_required", "invalid_session"].includes(body.state);
  const vehicles = body.vehicles;
  const select = byId("vehicle");
  select.replaceChildren(new Option("Velg en bil", ""));
  for (const vehicle of vehicles) {
    select.add(new Option(`${vehicle.name} \u00b7 VIN \u2026${vehicle.vin.slice(-6)}`, vehicle.vin));
  }
  if (body.selected_vin) selectedVin = body.selected_vin;
  select.value = selectedVin;
  byId("vehicle-picker").hidden = vehicles.length < 2;
  const vehicle = vehicles.find((item) => item.vin === body.selected_vin);
  byId("vehicle-name").textContent = vehicle ? vehicle.name : "ID.4";
  byId("vehicle-description").textContent = vehicle
    ? `Volkswagen`
    : "Venter p\u00e5 bekreftet datatilgang";
  renderTelemetry(body.telemetry, body.checked_at);
  byId("health-report").dataset.state = body.state;
  renderHealthReport(body.report || null, body.checked_at, body.report_message || undefined);
  const tone = body.state === "ready" ? "success" : ok ? "neutral" : "error";
  let message = body.message;
  if (body.state === "rate_limited" && body.next_check_at &&
      Number.isFinite(new Date(body.next_check_at).getTime())) {
    message += ` Neste sjekk: ${formatTime(body.next_check_at)}.`;
  }
  showNotice(titles[body.state] || "Kunne ikke hente bildata", message, tone);
}

async function load() {
  if (loading || authenticating) return;
  const request = new AbortController();
  const requestedVin = selectedVin;
  dashboardRequest = request;
  loading = true;
  lastSnapshot = null;
  updateControls();
  renderHealthReport(null, undefined, "Henter status fra VW Connect \u2026");
  try {
    let response;
    let body;
    try {
      const query = requestedVin ? `?vin=${encodeURIComponent(requestedVin)}` : "";
      response = await fetch(`/api/dashboard${query}`, {
        cache: "no-store",
        credentials: "omit",
        headers: { Accept: "application/json" },
        signal: request.signal,
      });
      body = await response.json();
      if (dashboardRequest !== request) return;
      if (!body || typeof body.state !== "string" ||
          typeof body.message !== "string" || !Array.isArray(body.vehicles) ||
          (requestedVin && body.selected_vin && body.selected_vin !== requestedVin) ||
          (body.report && (body.report.vin !== body.selected_vin ||
            !Array.isArray(body.report.warnings?.warningLights) ||
            !body.report.maintenance || typeof body.report.maintenance !== "object" ||
            Array.isArray(body.report.maintenance)))) {
        throw new Error("Unexpected backend response");
      }
    } catch (error) {
      if (error.name === "AbortError" || dashboardRequest !== request) return;
      console.error("Could not load dashboard:", error);
      renderTelemetry(null);
      byId("health-report").dataset.state = "error";
      renderHealthReport(null);
      showNotice(
        "Ingen kontakt med den lokale backenden",
        "Kontroller at Rust-serveren kj\u00f8rer, og \u00e5pne siden via adressen serveren oppgir. Ingen nye bildata er bekreftet.",
        "error",
      );
      return;
    }
    render(body, response.ok);
    lastSnapshot = body;
  } catch (error) {
    console.error("Could not render dashboard:", error);
    byId("health-report").dataset.state = "error";
    renderHealthReport(null);
    showNotice(
      "Kunne ikke vise bildata",
      "Det oppstod en feil i visningen av bildata. Last siden p\u00e5 nytt.",
      "error",
    );
  } finally {
    if (dashboardRequest === request) {
      dashboardRequest = null;
      loading = false;
      updateControls();
      nextRefreshAt = Date.now() + refreshIntervalMs;
      scheduleRefresh();
    }
  }
}

async function sync() {
  await checkLogin();
  if (Date.now() >= nextRefreshAt) await load();
}

byId("login").addEventListener("click", () => checkLogin(true));
byId("vehicle").addEventListener("change", (event) => {
  selectedVin = event.target.value;
  load();
});
document.addEventListener("visibilitychange", () => {
  if (!document.hidden) sync();
});
setInterval(() => {
  if (!document.hidden && !loading && !authenticating && lastSnapshot) {
    renderTelemetry(lastSnapshot.telemetry, lastSnapshot.checked_at);
    renderHealthReport(lastSnapshot.report || null, lastSnapshot.checked_at,
      lastSnapshot.report_message || undefined);
  }
}, 60_000);
scheduleRefresh();
sync();
