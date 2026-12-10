use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Clone, Serialize)]
pub struct Reading<T> {
    pub value: T,
    pub recorded_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Serialize)]
pub struct Telemetry {
    pub battery: Option<Reading<f64>>,
    pub range_km: Option<Reading<f64>>,
    pub charge_power_kw: Option<Reading<f64>>,
    pub remaining_seconds: Option<Reading<f64>>,
    pub odometer_km: Option<Reading<f64>>,
    pub charging_state: Option<Reading<String>>,
    pub locked: Option<Reading<bool>>,
}

impl Telemetry {
    pub fn has_data(&self) -> bool {
        self.battery.is_some()
            || self.range_km.is_some()
            || self.charge_power_kw.is_some()
            || self.remaining_seconds.is_some()
            || self.odometer_km.is_some()
            || self.charging_state.is_some()
    }
}

fn timestamp(data: &Map<String, Value>) -> Option<DateTime<Utc>> {
    data.get("carCapturedTimestamp")?
        .as_str()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

fn number(value: &Value) -> Option<f64> {
    let value = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (value.is_finite() && ![65535.0, 2147483647.0, 4294967295.0].contains(&value)).then_some(value)
}

fn numeric(
    data: Option<&Map<String, Value>>,
    key: &str,
    maximum: f64,
    factor: f64,
) -> Option<Reading<f64>> {
    let data = data?;
    let value = number(data.get(key)?)? * factor;
    (value.is_finite() && (0.0..=maximum).contains(&value)).then(|| Reading {
        value,
        recorded_at: timestamp(data),
    })
}

fn charging_state(data: &Map<String, Value>) -> Option<Reading<String>> {
    let value = match data.get("chargingState")?.as_str()? {
        "charging" | "CHARGE_STATE_CHARGING_HV_BATTERY" => "CHARGE_STATE_CHARGING_HV_BATTERY",
        "conservation" | "conservationCharging" | "CHARGE_STATE_CONSERVATION_CHARGING" => {
            "CHARGE_STATE_CONSERVATION_CHARGING"
        }
        "readyForCharging" | "CHARGE_STATE_READY_FOR_CHARGING" => "CHARGE_STATE_READY_FOR_CHARGING",
        "notReadyForCharging" | "CHARGE_STATE_NOT_READY_FOR_CHARGING" => {
            "CHARGE_STATE_NOT_READY_FOR_CHARGING"
        }
        "discharging" | "CHARGE_STATE_DISCHARGING" => "CHARGE_STATE_DISCHARGING",
        "chargePurposeReachedAndNotConservationCharging"
        | "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_NOT_CONSERVATION_CHARGING" => {
            "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_NOT_CONSERVATION_CHARGING"
        }
        "chargePurposeReachedAndConservation"
        | "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_CONSERVATION" => {
            "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_CONSERVATION"
        }
        _ => return None,
    };
    Some(Reading {
        value: value.to_owned(),
        recorded_at: timestamp(data),
    })
}

pub fn parse(
    charging: Option<&Map<String, Value>>,
    maintenance: Option<&Map<String, Value>>,
    warnings: Option<&Map<String, Value>>,
) -> Telemetry {
    let battery = charging
        .and_then(|data| data.get("batteryStatus"))
        .and_then(Value::as_object);
    let status = charging
        .and_then(|data| data.get("chargingStatus"))
        .and_then(Value::as_object);
    let odometer_km = [
        numeric(maintenance, "mileage_km", 2_000_000.0, 1.0),
        numeric(warnings, "mileage_km", 2_000_000.0, 1.0),
    ]
    .into_iter()
    .flatten()
    .max_by(|a, b| {
        a.value
            .total_cmp(&b.value)
            .then_with(|| a.recorded_at.cmp(&b.recorded_at))
    });
    Telemetry {
        battery: numeric(battery, "currentSOC_pct", 100.0, 1.0),
        range_km: numeric(battery, "cruisingRangeElectric_km", 2_000.0, 1.0),
        charge_power_kw: numeric(status, "chargePower_kW", 500.0, 1.0),
        remaining_seconds: numeric(
            status,
            "remainingChargingTimeToComplete_min",
            604_800.0,
            60.0,
        ),
        charging_state: status.and_then(charging_state),
        odometer_km,
        locked: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(charging: Value, maintenance: Value, warnings: Value) -> Telemetry {
        parse(
            charging.as_object(),
            maintenance.as_object(),
            warnings.as_object(),
        )
    }

    #[test]
    fn website_measurements_keep_their_own_timestamps_and_explicit_units() {
        let data = fixture(
            json!({
                "batteryStatus": {
                    "currentSOC_pct": 72,
                    "navigationTargetSOC_pct": 80,
                    "cruisingRangeElectric_km": 310,
                    "carCapturedTimestamp": "2026-11-27T12:00:00Z"
                },
                "chargingStatus": {
                    "chargingState": "charging",
                    "chargePower_kW": 7.2,
                    "remainingChargingTimeToComplete_min": 30,
                    "carCapturedTimestamp": "2026-11-27T12:01:00Z"
                }
            }),
            json!({"mileage_km": 12340, "carCapturedTimestamp": "2026-11-27T11:00:00Z"}),
            json!({"mileage_km": 12345, "carCapturedTimestamp": "2026-11-27T12:02:00Z"}),
        );
        assert!(data.has_data());
        let battery = data.battery.unwrap();
        assert_eq!(battery.value, 72.0);
        assert_eq!(
            battery.recorded_at.unwrap().to_rfc3339(),
            "2026-11-27T12:00:00+00:00"
        );
        assert_eq!(data.range_km.unwrap().value, 310.0);
        assert_eq!(data.charge_power_kw.unwrap().value, 7.2);
        let remaining = data.remaining_seconds.unwrap();
        assert_eq!(remaining.value, 1800.0);
        assert_eq!(
            remaining.recorded_at.unwrap().to_rfc3339(),
            "2026-11-27T12:01:00+00:00"
        );
        assert_eq!(data.odometer_km.unwrap().value, 12345.0);
        assert_eq!(
            data.charging_state.unwrap().value,
            "CHARGE_STATE_CHARGING_HV_BATTERY"
        );
        assert!(data.locked.is_none());
    }

    #[test]
    fn unavailable_or_invalid_numbers_are_never_estimated_from_other_fields() {
        for value in [
            Value::Null,
            json!(-1),
            json!(101),
            json!(65535),
            json!("NaN"),
            json!("Infinity"),
            json!(true),
        ] {
            let data = fixture(
                json!({"batteryStatus": {"currentSOC_pct": value, "navigationTargetSOC_pct": 80}}),
                json!({}),
                json!({}),
            );
            assert!(data.battery.is_none());
            assert!(!data.has_data());
        }
        for (key, maximum) in [
            ("chargePower_kW", 500.0),
            ("remainingChargingTimeToComplete_min", 10080.0),
        ] {
            let data = fixture(
                json!({"chargingStatus": {(key): maximum}}),
                json!({}),
                json!({}),
            );
            if key == "chargePower_kW" {
                assert_eq!(data.charge_power_kw.unwrap().value, maximum);
            } else {
                assert_eq!(data.remaining_seconds.unwrap().value, 604800.0);
            }
            let data = fixture(
                json!({"chargingStatus": {(key): maximum + 1.0}}),
                json!({}),
                json!({}),
            );
            assert!(data.charge_power_kw.is_none() && data.remaining_seconds.is_none());
        }
    }

    #[test]
    fn missing_component_timestamps_do_not_borrow_other_measurements_or_fetch_times() {
        let data = fixture(
            json!({
                "carCapturedTimestamp": "2026-11-27T12:00:00Z",
                "batteryStatus": {"currentSOC_pct": 50},
                "chargingStatus": {"chargePower_kW": 0, "carCapturedTimestamp": "invalid"}
            }),
            json!({"mileage_km": 12345}),
            json!({}),
        );
        assert!(data.battery.unwrap().recorded_at.is_none());
        assert!(data.charge_power_kw.unwrap().recorded_at.is_none());
        assert!(data.odometer_km.unwrap().recorded_at.is_none());
    }

    #[test]
    fn native_charging_states_are_normalized_without_inventing_unknown_states() {
        for (native, expected) in [
            ("charging", "CHARGE_STATE_CHARGING_HV_BATTERY"),
            ("conservation", "CHARGE_STATE_CONSERVATION_CHARGING"),
            ("notReadyForCharging", "CHARGE_STATE_NOT_READY_FOR_CHARGING"),
            ("readyForCharging", "CHARGE_STATE_READY_FOR_CHARGING"),
            ("discharging", "CHARGE_STATE_DISCHARGING"),
            (
                "chargePurposeReachedAndNotConservationCharging",
                "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_NOT_CONSERVATION_CHARGING",
            ),
            (
                "chargePurposeReachedAndConservation",
                "CHARGE_STATE_CHARGE_PURPOSE_REACHED_AND_CONSERVATION",
            ),
        ] {
            let data = fixture(
                json!({"chargingStatus": {"chargingState": native}}),
                json!({}),
                json!({}),
            );
            assert_eq!(data.charging_state.unwrap().value, expected);
        }
        let data = fixture(
            json!({"chargingStatus": {"chargingState": "unknown"}}),
            json!({}),
            json!({}),
        );
        assert!(data.charging_state.is_none());
    }

    #[test]
    fn charging_plug_and_command_history_are_not_door_lock_sensors() {
        let data = fixture(
            json!({"plugStatus": {"plugLockState": "locked"}, "messages": [{"action": "lock", "actionSuccess": true}]}),
            json!({}),
            json!({}),
        );
        assert!(data.locked.is_none());
        assert!(!data.has_data());
    }
}
