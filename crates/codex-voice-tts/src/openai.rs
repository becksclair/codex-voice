use codex_voice_core::{SpeechError, SpeechFormat, SpeechRequest, SpeechResult, SynthesizedSpeech};
use reqwest::Client;

use crate::config::{OpenAiRuntimeConfig, ResolvedPersona};
use crate::convert::convert_speech;
use crate::provider::TtsProvider;
use crate::provider_timeout::tts_timeout_for_input;
use crate::sanitize::sanitize_for_tts;

pub struct OpenAiSpeechClient {
    config: OpenAiRuntimeConfig,
    client: Client,
}

impl OpenAiSpeechClient {
    pub fn new(config: OpenAiRuntimeConfig) -> Result<Self, SpeechError> {
        let client = Client::builder()
            .build()
            .map_err(|e| SpeechError::Request(format!("failed to build HTTP client: {e}")))?;
        Ok(Self { config, client })
    }

    fn resolved_model_id<'a>(&'a self, request: &'a SpeechRequest) -> &'a str {
        self.config
            .models
            .iter()
            .find(|model| *model == &request.model_hint)
            .unwrap_or(&self.config.models[0])
    }

    async fn synthesize_inner(
        &self,
        request: &SpeechRequest,
        persona: Option<&ResolvedPersona>,
        native_voice: Option<&str>,
    ) -> SpeechResult<SynthesizedSpeech> {
        let input = sanitize_for_tts(&request.input, self.config.max_text_length)?;
        let model = self.resolved_model_id(request);
        let voice = persona
            .and_then(|persona| persona.openai.as_ref())
            .map(|voice| voice.voice_name.as_str())
            .or(native_voice)
            .unwrap_or(self.config.voice.as_str());
        let timeout = tts_timeout_for_input(self.config.timeout, &input);
        let url = format!("{}/audio/speech", self.config.base_url);

        let mut body = serde_json::json!({
            "model": model,
            "input": input,
            "voice": voice,
            "response_format": "wav",
        });
        if let Some(instructions) = delivery_instructions(persona, request.instructions.as_deref())
        {
            body["instructions"] = serde_json::Value::String(instructions);
        }
        if let Some(speed) = request.speed {
            body["speed"] = serde_json::json!(speed);
        }

        tracing::debug!(
            base_url = %self.config.base_url,
            model = %model,
            timeout_secs = timeout.as_secs(),
            text_chars = input.chars().count(),
            "sending OpenAI-compatible TTS request"
        );

        let response = tokio::time::timeout(timeout, async {
            let mut request_builder = self
                .client
                .post(&url)
                .timeout(timeout)
                .header("Content-Type", "application/json")
                .json(&body);
            if let Some(api_key) = self.config.api_key.as_deref() {
                request_builder = request_builder.bearer_auth(api_key);
            }
            request_builder.send().await.map_err(|e| {
                SpeechError::Request(format!("OpenAI-compatible TTS request failed: {e}"))
            })
        })
        .await
        .map_err(|_| {
            SpeechError::Request(format!(
                "OpenAI-compatible TTS request timed out after {}s",
                timeout.as_secs()
            ))
        })??;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(SpeechError::Service {
                status: status.as_u16(),
                message: format!("OpenAI-compatible TTS error: {text}"),
            });
        }

        let mime_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .unwrap_or_else(|| SpeechFormat::Wav.mime_type().to_string());
        let bytes = response.bytes().await.map_err(|e| {
            SpeechError::Request(format!(
                "failed to read OpenAI-compatible TTS response: {e}"
            ))
        })?;
        if bytes.is_empty() {
            return Err(SpeechError::Request(
                "OpenAI-compatible TTS returned empty audio".into(),
            ));
        }

        let native = SynthesizedSpeech {
            bytes,
            format: SpeechFormat::Wav,
            mime_type,
            prepared_input: None,
        };
        convert_speech(native, request.format).await
    }
}

fn delivery_instructions(
    persona: Option<&ResolvedPersona>,
    request_instructions: Option<&str>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(persona) = persona {
        if let Some(scene) = persona.prompt_scene.as_deref() {
            parts.push(format!("Scene: {scene}"));
        }
        if let Some(style) = persona.prompt_style.as_deref() {
            parts.push(format!("Style: {style}"));
        }
        if let Some(pacing) = persona.prompt_pacing.as_deref() {
            parts.push(format!("Pace: {pacing}"));
        }
        if let Some(sample) = persona.prompt_sample_context.as_deref() {
            parts.push(format!("Sample context: {sample}"));
        }
        parts.extend(
            persona
                .prompt_constraints
                .iter()
                .map(|constraint| format!("Constraint: {constraint}")),
        );
    }
    if let Some(instructions) = request_instructions
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(format!("Additional delivery hints: {instructions}"));
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[async_trait::async_trait]
impl TtsProvider for OpenAiSpeechClient {
    fn supports_inline_audio_tags(&self, _request: &SpeechRequest) -> bool {
        self.config.inline_audio_tags.unwrap_or(false)
    }

    fn resolved_model_id(&self, request: &SpeechRequest) -> SpeechResult<String> {
        Ok(self.resolved_model_id(request).to_string())
    }

    fn max_text_length(&self, _request: &SpeechRequest) -> usize {
        self.config.max_text_length
    }

    async fn synthesize(
        &self,
        request: &SpeechRequest,
        persona: Option<&ResolvedPersona>,
        native_voice: Option<&str>,
    ) -> SpeechResult<SynthesizedSpeech> {
        self.synthesize_inner(request, persona, native_voice).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn posts_openai_speech_json_without_auth_for_local_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "client closed before sending headers");
                request.extend_from_slice(&buffer[..read]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            assert!(headers.starts_with("POST /v1/audio/speech HTTP/1.1\r\n"));
            assert!(!headers.to_ascii_lowercase().contains("authorization:"));
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                })
                .unwrap();
            while request.len() - header_end < content_length {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0, "client closed before sending body");
                request.extend_from_slice(&buffer[..read]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&request[header_end..header_end + content_length]).unwrap();
            assert_eq!(body["model"], "pocket-tts");
            assert_eq!(body["input"], "hello local voice");
            assert_eq!(body["voice"], "vera");
            assert_eq!(body["response_format"], "wav");

            let payload = b"RIFFtest";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(payload).await.unwrap();
        });

        let client = OpenAiSpeechClient::new(OpenAiRuntimeConfig {
            api_key: None,
            base_url: format!("http://{addr}/v1"),
            voice: "vera".to_string(),
            models: vec!["pocket-tts".to_string()],
            inline_audio_tags: None,
            max_text_length: 6_000,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        let request = SpeechRequest {
            input: "hello local voice".to_string(),
            provider_hint: Some("openai".to_string()),
            model_hint: "pocket-tts".to_string(),
            voice_hint: None,
            speech_prep_enabled: Some(false),
            speech_prep_shorten_enabled: None,
            speech_prep_model_hint: None,
            speech_prep_reasoning_effort: None,
            speech_prep_timeout_ms: None,
            instructions: None,
            format: SpeechFormat::Wav,
            speed: None,
        };

        let speech = client.synthesize_inner(&request, None, None).await.unwrap();
        assert_eq!(speech.format, SpeechFormat::Wav);
        assert_eq!(speech.bytes.as_ref(), b"RIFFtest");
        server.await.unwrap();
    }
}
