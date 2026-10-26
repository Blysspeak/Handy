//! `diktor live sinks`: PipeWire sinks that the system-audio track can be
//! captured from. The widget renders the JSON and never talks to PipeWire.
//!
//! The graph is read the same way as the `PIPEWIRE_NODE` guard in
//! `audio.rs`: run `pw-dump` and parse its JSON with serde. A sink that cannot
//! be resolved to a stable serial, a node name and a description is skipped.
//! Monitor ports are not nodes and never appear here; a sink is addressed by
//! its node name or by its `object.serial`.
use serde::{Deserialize, Serialize};
use std::process::Command;

/// One capture candidate for the system track.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LiveSink {
    /// `object.serial`: stable within one PipeWire session.
    pub serial: u64,
    #[serde(rename = "nodeName")]
    pub node_name: String,
    pub description: String,
    #[serde(rename = "isDefault")]
    pub is_default: bool,
}

/// The parts of one `pw-dump` object this adapter uses. Unknown objects and
/// unknown properties are ignored.
#[derive(Deserialize)]
struct DumpObject {
    #[serde(default)]
    info: Option<Info>,
}

#[derive(Deserialize)]
struct Info {
    #[serde(default)]
    props: Props,
}

#[derive(Deserialize, Default)]
struct Props {
    #[serde(rename = "media.class", default)]
    media_class: Option<String>,
    /// Kept as a JSON value because PipeWire has emitted both a number and a
    /// string here; a type mismatch must skip the sink, not fail the listing.
    #[serde(rename = "object.serial", default)]
    object_serial: Option<serde_json::Value>,
    #[serde(rename = "node.name", default)]
    node_name: Option<String>,
    #[serde(rename = "node.description", default)]
    node_description: Option<String>,
    #[serde(rename = "node.nick", default)]
    node_nick: Option<String>,
}

/// Parse `pw-dump` output into sinks; `default_sink` is the node name from
/// `pactl get-default-sink`, if known.
pub fn parse_dump(json: &[u8], default_sink: Option<&str>) -> anyhow::Result<Vec<LiveSink>> {
    let objects: Vec<DumpObject> = serde_json::from_slice(json)?;
    let mut sinks = Vec::new();
    for object in objects {
        let Some(props) = object.info.map(|info| info.props) else {
            continue;
        };
        if props.media_class.as_deref() != Some("Audio/Sink") {
            continue;
        }
        let Some(serial) = props.object_serial.as_ref().and_then(serial_value) else {
            continue;
        };
        let Some(node_name) = props.node_name.filter(|name| !name.is_empty()) else {
            continue;
        };
        let description = props
            .node_description
            .filter(|text| !text.is_empty())
            .or(props.node_nick.filter(|text| !text.is_empty()))
            .unwrap_or_else(|| node_name.clone());
        let is_default = default_sink == Some(node_name.as_str());
        sinks.push(LiveSink {
            serial,
            node_name,
            description,
            is_default,
        });
    }
    Ok(sinks)
}

fn serial_value(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// `pw-dump` of the live graph. Failure is an error: an empty list would be
/// indistinguishable from "no sinks" and the picker would lie.
fn dump() -> anyhow::Result<Vec<u8>> {
    let output = Command::new("pw-dump")
        .output()
        .map_err(|error| anyhow::anyhow!("pw-dump failed: {error}"))?;
    anyhow::ensure!(
        output.status.success(),
        "pw-dump exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

/// The default sink's node name; absent if `pactl` cannot tell.
pub fn default_sink() -> Option<String> {
    let output = Command::new("pactl")
        .args(["get-default-sink"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// The real graph, read once for the panel.
pub fn sinks() -> anyhow::Result<Vec<LiveSink>> {
    parse_dump(&dump()?, default_sink().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured on 2026-10-26 from this machine (three sinks, one source).
    const DUMP: &[u8] = include_bytes!("../../tests/fixtures/live/pw-dump.json");
    const DEFAULT: &str = "bluez_output.B0_F0_0C_63_8D_73.1";

    #[test]
    fn sink_listing_marks_the_default_and_keeps_node_names() {
        let sinks = parse_dump(DUMP, Some(DEFAULT)).unwrap();
        assert_eq!(sinks.len(), 3);
        assert_eq!(
            sinks.iter().filter(|sink| sink.is_default).count(),
            1,
            "exactly one default"
        );
        let default = sinks.iter().find(|sink| sink.is_default).unwrap();
        assert_eq!(default.node_name, DEFAULT);
        assert_eq!(default.serial, 17689);
        assert_eq!(default.description, "UGREEN Studio Pro");
        assert!(
            sinks
                .iter()
                .any(|sink| sink.node_name == "alsa_output.pci-0000_01_00.1.hdmi-stereo"),
            "node names are preserved"
        );
        assert!(
            sinks.iter().all(|sink| sink.node_name != "monitor"),
            "monitor ports are not sinks"
        );
    }

    #[test]
    fn unresolvable_sinks_are_skipped() {
        let dump = br#"[
            {"info":{"props":{"media.class":"Audio/Sink","node.name":"no-serial"}}},
            {"info":{"props":{"media.class":"Audio/Sink","object.serial":7}}},
            {"info":{"props":{"media.class":"Audio/Source","object.serial":8,
                "node.name":"a-microphone"}}},
            {"info":{"props":{"media.class":"Audio/Sink","object.serial":"9",
                "node.name":"string-serial","node.nick":"String serial"}}}
        ]"#;
        let sinks = parse_dump(dump, Some("string-serial")).unwrap();
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].serial, 9);
        assert_eq!(sinks[0].description, "String serial");
        assert!(sinks[0].is_default);
    }
}
