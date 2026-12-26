//! Voice v1: JSON text for control, little-endian signed 16-bit mono PCM for audio.
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/v1/realtime";
pub const INPUT_RATE: u32 = 16_000;
pub const INPUT_SAMPLES: usize = 512;
pub const OUTPUT_RATE: u32 = 44_100;
pub const MAX_AUDIO_SAMPLES: usize = 2048;

/// Server-owned capabilities available to a realtime connection.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ServerTool {
    WebFetch,
    WebSearch,
}

impl ServerTool {
    pub fn name(self) -> &'static str {
        match self {
            Self::WebFetch => "web_fetch",
            Self::WebSearch => "web_search",
        }
    }
}

/// Zero tools and no audio by default. Speech engines are server details.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RealtimeOptions {
    pub model: Option<crate::ModelConfig>,
    /// Overrides the model preference, including when using the server's default router.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<celeste_core::Reasoning>,
    pub instructions: Option<String>,
    pub tools: Vec<celeste_core::ToolSpec>,
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub server_tools: std::collections::BTreeSet<ServerTool>,
    pub audio_input: bool,
    pub audio_output: bool,
}

impl RealtimeOptions {
    pub fn model(mut self, model: crate::ModelConfig) -> Self {
        self.model = Some(model);
        self
    }

    pub fn reasoning(mut self, reasoning: celeste_core::Reasoning) -> Self {
        self.reasoning = Some(reasoning);
        self
    }

    /// Request one server tool. `Ready` reports the subset actually available.
    pub fn server_tool(mut self, tool: ServerTool) -> Self {
        self.server_tools.insert(tool);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Open {
        options: RealtimeOptions,
    },
    Say {
        text: String,
    },
    SetContext {
        key: String,
        value: serde_json::Value,
    },
    RemoveContext {
        key: String,
    },
    ClearContext,
    Inform {
        text: String,
    },
    Notify {
        text: String,
    },
    Speak {
        text: String,
    },
    Interrupt,
    ToolResult {
        request: u64,
        result: Result<String, String>,
    },
    /// Opt into SegmentEnd markers and playback-aware interruption history.
    StartTracked {
        #[serde(default)]
        web: bool,
    },
    /// One-based segment, acknowledged in order after device rendering.
    Played {
        id: u64,
        segment: u64,
    },
    /// Legacy mode: no playback markers or acknowledgements.
    Start {
        #[serde(default)]
        web: bool,
    },
}

/// Final pause classification. Duration includes waiting for the shared model.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct TurnMetrics {
    pub probability: Option<f32>,
    pub classifier_ms: u64,
    pub continuations: u32,
    pub timed_out: bool,
    pub limit: bool,
}

/// Response-relative server milestones. Synthesis can overlap model and tool work.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Activity {
    FirstText,
    FirstPhraseQueued,
    ToolStarted { call_id: String },
    ToolFinished { call_id: String },
    GenerationFinished,
    SynthesisStarted { segment: u64 },
    SynthesisFinished { segment: u64 },
    FirstAudioSent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Transcribing,
    InputMetrics {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnMetrics>,
        speech_ms: u64,
        endpoint_ms: u64,
        queue_ms: u64,
        inference_ms: u64,
    },
    SegmentMetrics {
        id: u64,
        segment: u64,
        characters: u64,
        samples: u64,
        queue_ms: u64,
        inference_ms: u64,
    },
    ToolCall {
        request: u64,
        call: celeste_core::ToolCall,
    },
    ToolCancel {
        request: u64,
    },
    Activity {
        id: u64,
        activity: Activity,
        elapsed_ms: u64,
    },
    Ready {
        tools: Vec<String>,
    },
    SpeechStarted,
    Transcript {
        text: String,
    },
    /// Direct speech, with no model generation or conversation entry.
    VerbatimStarted {
        id: u64,
    },
    ResponseStarted {
        id: u64,
    },
    Text {
        id: u64,
        text: String,
    },
    Tool {
        id: u64,
        name: String,
    },
    /// Follows the last PCM frame of this segment on a tracked connection.
    SegmentEnd {
        id: u64,
        segment: u64,
    },
    Interrupted {
        id: u64,
    },
    /// No more audio will be sent for this response. Playback may still be in progress.
    Done {
        id: u64,
    },
    Error {
        message: String,
    },
}

fn append_pcm(bytes: &mut Vec<u8>, samples: &[f32]) {
    for sample in samples {
        bytes.extend_from_slice(&((sample * 32768.).round() as i16).to_le_bytes());
    }
}
fn pcm(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32768.)
        .collect()
}

pub fn encode_input(samples: &[f32]) -> Option<Vec<u8>> {
    if samples.len() != INPUT_SAMPLES {
        return None;
    }
    let mut data = Vec::with_capacity(INPUT_SAMPLES * 2);
    append_pcm(&mut data, samples);
    Some(data)
}
pub fn decode_input(bytes: &[u8]) -> Option<Vec<f32>> {
    (bytes.len() == INPUT_SAMPLES * 2).then(|| pcm(bytes))
}

pub fn encode_output(id: u64, samples: &[f32]) -> Option<Vec<u8>> {
    if id == 0 || !(1..=MAX_AUDIO_SAMPLES).contains(&samples.len()) {
        return None;
    }
    let mut data = Vec::with_capacity(8 + samples.len() * 2);
    data.extend_from_slice(&id.to_le_bytes());
    append_pcm(&mut data, samples);
    Some(data)
}

pub fn decode_output(bytes: &[u8]) -> Option<(u64, Vec<f32>)> {
    let (prefix, data) = bytes.split_first_chunk::<8>()?;
    let id = u64::from_le_bytes(*prefix);
    (id != 0 && (2..=2 * MAX_AUDIO_SAMPLES).contains(&data.len()) && data.len().is_multiple_of(2))
        .then(|| (id, pcm(data)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_tools_are_explicit_and_idempotent() {
        let options = RealtimeOptions::default();
        assert!(options.server_tools.is_empty());
        let options = options
            .server_tool(ServerTool::WebSearch)
            .server_tool(ServerTool::WebSearch);
        let wire = serde_json::to_value(&options).unwrap();
        assert!(wire.get("web").is_none());
        assert_eq!(wire["server_tools"], serde_json::json!(["web_search"]));
        assert_eq!(
            serde_json::from_value::<RealtimeOptions>(wire).unwrap(),
            options
        );
        assert!(serde_json::from_str::<RealtimeOptions>(r#"{"server_tools":["bash"]}"#).is_err());
    }

    #[test]
    fn audio_bounds_and_byte_order() {
        assert!(decode_input(&[0; 3]).is_none());
        assert!(encode_input(&[0.; 3]).is_none());
        let frame = encode_input(&[-0.5; INPUT_SAMPLES]).unwrap();
        assert_eq!(decode_input(&frame).unwrap(), [-0.5; INPUT_SAMPLES]);
        let mut data = encode_output(42, &[-1., 0.5, 1.]).unwrap();
        assert_eq!(data, [42, 0, 0, 0, 0, 0, 0, 0, 0, 128, 0, 64, 255, 127]);
        assert_eq!(decode_output(&data).unwrap().0, 42);
        data.pop();
        assert!(decode_output(&data).is_none());
        assert!(decode_output(&[0; 10]).is_none());
        assert!(encode_output(1, &[0.; MAX_AUDIO_SAMPLES + 1]).is_none());
    }
}
