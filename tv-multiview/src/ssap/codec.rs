use crate::domain::{Host, TvMode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use thiserror::Error;

pub const GET_CURRENT_APP: &str = "com.webos.applicationManager/getForegroundAppInfo";
pub const GET_INPUTS: &str = "tv/getExternalInputList";
pub const GET_SYSTEM_SETTINGS: &str = "settings/getSystemSettings";
pub const SET_INPUT: &str = "tv/switchInput";
pub const CREATE_ALERT: &str = "system.notifications/createAlert";
pub const CLOSE_ALERT: &str = "system.notifications/closeAlert";
pub const CURRENT_APP_SUBSCRIPTION_ID: &str = "subscribe-current-app";
pub const MULTIVIEW_SUBSCRIPTION_ID: &str = "subscribe-multiview";

pub fn registration(client_key: &str) -> Value {
    json!({
        "type": "register",
        "id": "register-0",
        "payload": {
            "client-key": client_key,
            "forcePairing": false,
            "pairingType": "PROMPT",
            "manifest": manifest(),
        }
    })
}

pub fn request(id: &str, uri: &str, payload: Value) -> Value {
    json!({
        "id": id,
        "type": "request",
        "uri": format!("ssap://{uri}"),
        "payload": payload,
    })
}

pub fn subscription() -> Value {
    json!({
        "id": CURRENT_APP_SUBSCRIPTION_ID,
        "type": "subscribe",
        "uri": format!("ssap://{GET_CURRENT_APP}"),
        "payload": {}
    })
}

pub fn multiview_status_payload() -> Value {
    json!({
        "category": "option",
        "keys": ["multiViewStatus"]
    })
}

pub fn multiview_subscription() -> Value {
    json!({
        "id": MULTIVIEW_SUBSCRIPTION_ID,
        "type": "subscribe",
        "uri": format!("ssap://{GET_SYSTEM_SETTINGS}"),
        "payload": multiview_status_payload()
    })
}

pub fn response_id(message: &Value) -> Option<&str> {
    message.get("id")?.as_str()
}

pub fn successful_payload(message: &Value) -> Result<&Value, CodecError> {
    if message.get("type").and_then(Value::as_str) == Some("error") {
        return Err(CodecError::Command(
            message
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown SSAP error")
                .to_string(),
        ));
    }
    let payload = message.get("payload").ok_or(CodecError::MissingPayload)?;
    let success = payload
        .get("returnValue")
        .and_then(Value::as_bool)
        .or_else(|| payload.get("subscribed").and_then(Value::as_bool));
    if success == Some(false) {
        return Err(CodecError::Command(message.to_string()));
    }
    Ok(payload)
}

pub fn registered_client_key(message: &Value) -> Result<Option<&str>, CodecError> {
    match message.get("type").and_then(Value::as_str) {
        Some("registered") => Ok(message
            .get("payload")
            .and_then(|payload| payload.get("client-key"))
            .and_then(Value::as_str)),
        Some("response") => Ok(None),
        Some("error") => Err(CodecError::Command(message.to_string())),
        _ => Err(CodecError::UnexpectedRegistration(message.to_string())),
    }
}

pub fn parse_current_input(
    payload: &Value,
    inputs: &BTreeMap<Host, String>,
) -> Result<Option<Host>, CodecError> {
    let app_id = payload
        .get("appId")
        .and_then(Value::as_str)
        .ok_or(CodecError::MissingField("appId"))?;
    Ok(inputs.iter().find_map(|(host, input_id)| {
        let expected_app = format!(
            "com.webos.app.{}",
            input_id.to_ascii_lowercase().replace('_', "")
        );
        (app_id.eq_ignore_ascii_case(input_id) || app_id.eq_ignore_ascii_case(&expected_app))
            .then_some(*host)
    }))
}

pub fn parse_signals(
    payload: &Value,
    inputs: &BTreeMap<Host, String>,
) -> Result<BTreeMap<Host, bool>, CodecError> {
    let devices = payload
        .get("devices")
        .and_then(Value::as_array)
        .ok_or(CodecError::MissingField("devices"))?;
    Ok(inputs
        .iter()
        .map(|(host, input_id)| {
            let present = devices.iter().find_map(|device| {
                let id = device.get("id").and_then(Value::as_str)?;
                id.eq_ignore_ascii_case(input_id).then(|| {
                    device
                        .get("hdmiSignalExist")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
            });
            (*host, present.unwrap_or(false))
        })
        .collect())
}

pub fn parse_multiview_status(payload: &Value) -> Result<TvMode, CodecError> {
    let status = payload
        .get("settings")
        .and_then(|settings| settings.get("multiViewStatus"))
        .and_then(Value::as_str)
        .ok_or(CodecError::MissingField("settings.multiViewStatus"))?;
    Ok(match status {
        "on" => TvMode::Multiview,
        "off" => TvMode::Fullscreen,
        _ => TvMode::Unknown,
    })
}

fn manifest() -> Value {
    json!({
        "manifestVersion": 1,
        "permissions": [
            "LAUNCH", "LAUNCH_WEBAPP", "APP_TO_APP", "CLOSE", "TEST_OPEN",
            "TEST_PROTECTED", "CONTROL_AUDIO", "CONTROL_DISPLAY",
            "CONTROL_INPUT_JOYSTICK", "CONTROL_INPUT_MEDIA_RECORDING",
            "CONTROL_INPUT_MEDIA_PLAYBACK", "CONTROL_INPUT_TV", "CONTROL_POWER",
            "CONTROL_TV_SCREEN", "READ_APP_STATUS", "READ_CURRENT_CHANNEL",
            "READ_INPUT_DEVICE_LIST", "READ_NETWORK_STATE", "READ_RUNNING_APPS",
            "READ_TV_CHANNEL_LIST", "WRITE_NOTIFICATION_TOAST", "READ_POWER_STATE",
            "READ_COUNTRY_INFO", "CONTROL_INPUT_TEXT", "CONTROL_MOUSE_AND_KEYBOARD",
            "READ_INSTALLED_APPS", "READ_SETTINGS", "READ_STORAGE_DEVICE_LIST",
            "WRITE_NOTIFICATION_ALERT", "WRITE_SETTINGS"
        ]
    })
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CodecError {
    #[error("SSAP response has no payload")]
    MissingPayload,
    #[error("SSAP payload is missing {0}")]
    MissingField(&'static str),
    #[error("SSAP command failed: {0}")]
    Command(String),
    #[error("unexpected registration response: {0}")]
    UnexpectedRegistration(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> BTreeMap<Host, String> {
        BTreeMap::from([
            (Host::Controller, "HDMI_4".to_string()),
            (Host::Right, "HDMI_3".to_string()),
            (Host::Left, "HDMI_2".to_string()),
        ])
    }

    #[test]
    fn parses_live_g4_input_and_signal_fields() {
        assert_eq!(
            parse_current_input(&json!({"appId": "com.webos.app.hdmi4"}), &inputs()).unwrap(),
            Some(Host::Controller)
        );
        let signals = parse_signals(
            &json!({
                "devices": [
                    {"id": "HDMI_2", "hdmiSignalExist": false},
                    {"id": "HDMI_3", "hdmiSignalExist": false},
                    {"id": "HDMI_4", "hdmiSignalExist": true}
                ]
            }),
            &inputs(),
        )
        .unwrap();
        assert_eq!(signals.get(&Host::Controller), Some(&true));
        assert_eq!(signals.get(&Host::Left), Some(&false));
    }

    #[test]
    fn subscribes_to_supported_foreground_app_updates() {
        let message = subscription();
        assert_eq!(message["id"], CURRENT_APP_SUBSCRIPTION_ID);
        assert_eq!(
            message["uri"],
            "ssap://com.webos.applicationManager/getForegroundAppInfo"
        );
    }

    #[test]
    fn registration_contains_existing_client_key_without_logging_it() {
        let message = registration("secret-key");
        assert_eq!(message["payload"]["client-key"], "secret-key");
        assert_eq!(message["type"], "register");
    }

    #[test]
    fn subscribes_to_multiview_status_setting() {
        let message = multiview_subscription();
        assert_eq!(message["id"], MULTIVIEW_SUBSCRIPTION_ID);
        assert_eq!(message["type"], "subscribe");
        assert_eq!(message["uri"], "ssap://settings/getSystemSettings");
        assert_eq!(message["payload"]["category"], "option");
        assert_eq!(message["payload"]["keys"], json!(["multiViewStatus"]));
    }

    #[test]
    fn parses_multiview_status_values() {
        assert_eq!(
            parse_multiview_status(&json!({"settings": {"multiViewStatus": "on"}})).unwrap(),
            TvMode::Multiview
        );
        assert_eq!(
            parse_multiview_status(&json!({"settings": {"multiViewStatus": "off"}})).unwrap(),
            TvMode::Fullscreen
        );
        assert_eq!(
            parse_multiview_status(&json!({"settings": {"multiViewStatus": "pip"}})).unwrap(),
            TvMode::Unknown
        );
        assert_eq!(
            parse_multiview_status(&json!({"settings": {}})),
            Err(CodecError::MissingField("settings.multiViewStatus"))
        );
    }
}
