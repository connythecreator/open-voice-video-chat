//! Loading capture and playback pipelines from a TOML file.
//!
//! The file has two top-level tables, `[capture]` and `[playback]`, each
//! matching [`AudioPipeline`]. Both graphs are validated and must have the
//! role their table names imply, so a playback graph cannot be loaded as the
//! microphone chain. Unknown top-level keys are rejected.
//!
//! ```toml
//! [capture]
//! nodes = [...]
//! inputs = ["capture"]
//! output = "encode"
//! role = "Capture"
//!
//! [playback]
//! nodes = [...]
//! inputs = ["decode-0", "decode-1"]
//! output = "playback"
//! role = "Playback"
//! ```

use std::fs;
use std::path::Path;

use ovvc_media::pipeline::{AudioNodeKind, AudioPipeline, MAX_SOURCES, PipelineRole};
use serde::{Deserialize, Serialize};

use crate::error::{AudioError, Result};

/// Both processing graphs for one call.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineConfig {
    /// Microphone chain ending at the encoder.
    pub capture: AudioPipeline,
    /// Remote-audio chain from decoders to the speaker.
    pub playback: AudioPipeline,
}

/// Read, parse and validate a pipeline configuration file.
pub fn load(path: &Path) -> Result<PipelineConfig> {
    let text = fs::read_to_string(path)?;
    let config: PipelineConfig = toml::from_str(&text)
        .map_err(|err| AudioError::Config(format!("invalid pipeline config: {err}")))?;
    config
        .capture
        .validate()
        .map_err(|err| AudioError::Config(format!("capture pipeline is invalid: {err}")))?;
    config
        .playback
        .validate()
        .map_err(|err| AudioError::Config(format!("playback pipeline is invalid: {err}")))?;
    if config.capture.role != PipelineRole::Capture {
        return Err(AudioError::Config(format!(
            "capture pipeline has role {:?}, expected Capture",
            config.capture.role
        )));
    }
    if config.playback.role != PipelineRole::Playback {
        return Err(AudioError::Config(format!(
            "playback pipeline has role {:?}, expected Playback",
            config.playback.role
        )));
    }
    require_executable(&config.capture, PipelineRole::Capture)
        .map_err(|message| AudioError::Config(format!("capture pipeline {message}")))?;
    require_executable(&config.playback, PipelineRole::Playback)
        .map_err(|message| AudioError::Config(format!("playback pipeline {message}")))?;
    Ok(config)
}

/// Reject a graph the engine would not execute as written.
///
/// The engine applies exactly one capture gain before the encoder and exactly
/// one playback gain after the mixer, so that is the only shape it can honour.
/// A graph with a second gain, a gain in the wrong place, or a node the engine
/// does not run would load and then be silently ignored. Rejecting it keeps
/// the configuration honest.
pub(crate) fn require_executable(
    pipeline: &AudioPipeline,
    role: PipelineRole,
) -> std::result::Result<(), String> {
    for node in &pipeline.nodes {
        let executable = match role {
            PipelineRole::Capture => matches!(
                node.kind,
                AudioNodeKind::Capture | AudioNodeKind::Gain | AudioNodeKind::Encode
            ),
            PipelineRole::Playback => matches!(
                node.kind,
                AudioNodeKind::Decode
                    | AudioNodeKind::Mixer
                    | AudioNodeKind::Gain
                    | AudioNodeKind::Playback
            ),
        };
        if !executable {
            return Err(format!(
                "node {:?} is {:?}, which the audio engine cannot run yet",
                node.id, node.kind
            ));
        }
        if node.kind == AudioNodeKind::Gain {
            gain_value(node)?;
        }
    }
    match role {
        PipelineRole::Capture => require_capture_shape(pipeline),
        PipelineRole::Playback => require_playback_shape(pipeline),
    }
}

/// The one gain value a node asks for, defaulting to unity.
fn gain_value(node: &ovvc_media::pipeline::AudioNode) -> std::result::Result<f32, String> {
    let Some(raw) = node.params.get("gain") else {
        return Ok(1.0);
    };
    let gain = raw
        .trim()
        .parse::<f32>()
        .map_err(|_| format!("node {:?} has a non-numeric gain {raw:?}", node.id))?;
    if !gain.is_finite() || gain < 0.0 {
        return Err(format!(
            "node {:?} has gain {gain}, expected a finite value >= 0",
            node.id
        ));
    }
    Ok(gain)
}

fn require_capture_shape(pipeline: &AudioPipeline) -> std::result::Result<(), String> {
    let captures: Vec<_> = pipeline
        .nodes
        .iter()
        .filter(|node| node.kind == AudioNodeKind::Capture)
        .collect();
    let gains: Vec<_> = pipeline
        .nodes
        .iter()
        .filter(|node| node.kind == AudioNodeKind::Gain)
        .collect();
    let encodes: Vec<_> = pipeline
        .nodes
        .iter()
        .filter(|node| node.kind == AudioNodeKind::Encode)
        .collect();
    if captures.len() != 1 || gains.len() != 1 || encodes.len() != 1 {
        return Err(
            "must be exactly capture -> gain -> encode: one capture, one gain and one encode node"
                .to_string(),
        );
    }
    let (capture, gain, encode) = (captures[0], gains[0], encodes[0]);
    let single_input =
        |inputs: &[String], expected: &str| inputs.len() == 1 && inputs[0] == expected;
    if pipeline.nodes.len() != 3
        || !single_input(&pipeline.inputs, &capture.id)
        || !capture.inputs.is_empty()
        || !single_input(&gain.inputs, &capture.id)
        || !single_input(&encode.inputs, &gain.id)
        || pipeline.output != encode.id
    {
        return Err(
            "must be exactly capture -> gain -> encode; the engine applies the one gain before \
             encoding and ignores any other ordering"
                .to_string(),
        );
    }
    Ok(())
}

fn require_playback_shape(pipeline: &AudioPipeline) -> std::result::Result<(), String> {
    let mixers: Vec<_> = pipeline
        .nodes
        .iter()
        .filter(|node| node.kind == AudioNodeKind::Mixer)
        .collect();
    let gains: Vec<_> = pipeline
        .nodes
        .iter()
        .filter(|node| node.kind == AudioNodeKind::Gain)
        .collect();
    let playbacks: Vec<_> = pipeline
        .nodes
        .iter()
        .filter(|node| node.kind == AudioNodeKind::Playback)
        .collect();
    let decoders: Vec<_> = pipeline
        .nodes
        .iter()
        .filter(|node| node.kind == AudioNodeKind::Decode)
        .collect();
    if mixers.len() != 1 || gains.len() != 1 || playbacks.len() != 1 {
        return Err(
            "must be exactly decode* -> mixer -> gain -> playback: one mixer, one gain and one \
             playback node"
                .to_string(),
        );
    }
    let (mixer, gain, playback) = (mixers[0], gains[0], playbacks[0]);
    let single_input =
        |inputs: &[String], expected: &str| inputs.len() == 1 && inputs[0] == expected;
    if pipeline.nodes.len() != decoders.len() + 3
        || pipeline.output != playback.id
        || pipeline.inputs.len() != decoders.len()
        || pipeline
            .inputs
            .iter()
            .any(|input| !decoders.iter().any(|node| &node.id == input))
        || decoders.iter().any(|node| !node.inputs.is_empty())
        || mixer.inputs.len() != pipeline.inputs.len()
        || pipeline
            .inputs
            .iter()
            .any(|input| !mixer.inputs.contains(input))
        || !single_input(&gain.inputs, &mixer.id)
        || !single_input(&playback.inputs, &gain.id)
    {
        return Err(
            "must be exactly decode* -> mixer -> gain -> playback; every decode root must feed \
             the mixer, which feeds the gain and then playback"
                .to_string(),
        );
    }
    Ok(())
}

/// The capture graph the engine can actually run: capture, gain, encode.
///
/// [`AudioPipeline::capture_default`] declares the full DSP chain for a later
/// phase. Until those nodes are executed, shipping that graph would claim
/// processing the engine does not perform, so the default is the executable
/// subset.
fn executable_capture() -> AudioPipeline {
    use ovvc_media::pipeline::AudioNode;

    let node = |id: &str, kind: AudioNodeKind, inputs: &[&str]| AudioNode {
        id: id.to_string(),
        kind,
        inputs: inputs.iter().map(|input| (*input).to_string()).collect(),
        plugin: None,
        params: Default::default(),
    };
    AudioPipeline {
        nodes: vec![
            node("capture", AudioNodeKind::Capture, &[]),
            node("gain", AudioNodeKind::Gain, &["capture"]),
            node("encode", AudioNodeKind::Encode, &["gain"]),
        ],
        inputs: vec!["capture".to_string()],
        output: "encode".to_string(),
        role: PipelineRole::Capture,
    }
}

/// The graphs ovvc ships with.
pub fn default_pipelines() -> PipelineConfig {
    PipelineConfig {
        capture: executable_capture(),
        playback: AudioPipeline::playback_for(MAX_SOURCES),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_pipelines_validate_with_the_expected_roles() {
        let config = default_pipelines();
        assert_eq!(config.capture.role, PipelineRole::Capture);
        assert_eq!(config.playback.role, PipelineRole::Playback);
        assert_eq!(config.playback.inputs.len(), MAX_SOURCES);
        config.capture.validate().expect("capture default");
        config.playback.validate().expect("playback default");
        require_executable(&config.capture, PipelineRole::Capture).expect("executable capture");
        require_executable(&config.playback, PipelineRole::Playback).expect("executable playback");
    }

    #[test]
    fn an_extra_or_misplaced_gain_is_rejected() {
        use ovvc_media::pipeline::{AudioNode, AudioPipeline};

        let node = |id: &str, kind: AudioNodeKind, inputs: &[&str]| AudioNode {
            id: id.to_string(),
            kind,
            inputs: inputs.iter().map(|input| (*input).to_string()).collect(),
            plugin: None,
            params: Default::default(),
        };

        // Two capture gains: the engine applies only the first, so the second
        // would be silently ignored.
        let capture = AudioPipeline {
            nodes: vec![
                node("capture", AudioNodeKind::Capture, &[]),
                node("gain-a", AudioNodeKind::Gain, &["capture"]),
                node("gain-b", AudioNodeKind::Gain, &["gain-a"]),
                node("encode", AudioNodeKind::Encode, &["gain-b"]),
            ],
            inputs: vec!["capture".to_string()],
            output: "encode".to_string(),
            role: PipelineRole::Capture,
        };
        let error = require_executable(&capture, PipelineRole::Capture)
            .expect_err("a second gain must be refused");
        assert!(error.contains("capture -> gain -> encode"), "{error}");

        // A playback gain before the mixer: the engine applies the mixer gain
        // after summing, so this ordering is not executed.
        let playback = AudioPipeline {
            nodes: vec![
                node("decode-0", AudioNodeKind::Decode, &[]),
                node("gain", AudioNodeKind::Gain, &["decode-0"]),
                node("mixer", AudioNodeKind::Mixer, &["gain"]),
                node("playback", AudioNodeKind::Playback, &["mixer"]),
            ],
            inputs: vec!["decode-0".to_string()],
            output: "playback".to_string(),
            role: PipelineRole::Playback,
        };
        let error = require_executable(&playback, PipelineRole::Playback)
            .expect_err("a gain before the mixer must be refused");
        assert!(
            error.contains("decode* -> mixer -> gain -> playback"),
            "{error}"
        );
    }

    #[test]
    fn a_written_config_round_trips_through_toml_and_load() {
        let config = default_pipelines();
        let text = toml::to_string(&config).expect("serialise pipelines");
        let parsed: PipelineConfig = toml::from_str(&text).expect("parse pipelines");
        assert_eq!(parsed, config);

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("pipelines.toml");
        fs::write(&path, &text).expect("write");
        let loaded = load(&path).expect("load");
        assert_eq!(loaded, config);
    }

    #[test]
    fn dsp_nodes_the_engine_does_not_run_are_rejected() {
        let mut config = PipelineConfig {
            capture: AudioPipeline::capture_default(),
            playback: default_pipelines().playback,
        };
        let text = toml::to_string(&config).expect("serialise");
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("declarative.toml");
        fs::write(&path, text).expect("write");

        let err = load(&path).expect_err("a declared DSP graph is not executed");
        assert!(
            err.to_string().contains("cannot run yet"),
            "unexpected error: {err}"
        );

        // A graph with only the executable nodes still loads.
        config.capture = executable_capture();
        let text = toml::to_string(&config).expect("serialise executable graph");
        fs::write(&path, text).expect("write");
        load(&path).expect("an executable graph must load");
    }

    #[test]
    fn a_role_mismatch_is_rejected() {
        let mut config = default_pipelines();
        config.capture.role = PipelineRole::Playback;
        let text = toml::to_string(&config).expect("serialise");
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("bad-role.toml");
        fs::write(&path, text).expect("write");

        let err = load(&path).expect_err("role mismatch must fail");
        assert!(
            err.to_string().contains("capture pipeline"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn unknown_top_level_keys_are_rejected() {
        let text = "[capture]\nnodes = []\ninputs = []\noutput = \"x\"\nrole = \"Capture\"\n\
                    [playback]\nnodes = []\ninputs = []\noutput = \"y\"\nrole = \"Playback\"\n\
                    [extra]\nkey = 1\n";
        let err = toml::from_str::<PipelineConfig>(text).expect_err("unknown key must fail");
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn a_missing_table_is_rejected() {
        let text = "[capture]\nnodes = []\ninputs = []\noutput = \"x\"\nrole = \"Capture\"\n";
        assert!(toml::from_str::<PipelineConfig>(text).is_err());
    }
}
