#[allow(clippy::result_large_err)]
pub mod proto {
    tonic::include_proto!("jarvis.audio.v1");
}

use futures::stream;
use proto::audio_pipeline_client::AudioPipelineClient;
use proto::{AudioChunk, AudioRequest, TranscriptResponse};

const CHUNK_BYTES: usize = 16 * 1024;

pub async fn transcribe_pcm(
    grpc_url: &str,
    trace_id: &str,
    pcm_bytes: Vec<u8>,
    sample_rate: i32,
) -> Result<TranscriptResponse, String> {
    let mut client = AudioPipelineClient::connect(grpc_url.to_string())
        .await
        .map_err(|e| format!("failed to connect gRPC at {grpc_url}: {e}"))?;

    let mut chunks = Vec::new();
    if pcm_bytes.is_empty() {
        chunks.push(AudioChunk {
            trace_id: trace_id.to_string(),
            pcm_data: Vec::new(),
            sample_rate,
            is_final: true,
        });
    } else {
        let total = pcm_bytes.len();
        for (idx, slice) in pcm_bytes.chunks(CHUNK_BYTES).enumerate() {
            let sent = (idx + 1) * CHUNK_BYTES;
            chunks.push(AudioChunk {
                trace_id: trace_id.to_string(),
                pcm_data: slice.to_vec(),
                sample_rate,
                is_final: sent >= total,
            });
        }
    }

    let response = client
        .transcribe_stream(stream::iter(chunks))
        .await
        .map_err(|e| format!("gRPC TranscribeStream failed: {e}"))?;

    Ok(response.into_inner())
}

pub async fn fetch_audio(
    grpc_url: &str,
    trace_id: &str,
    audio_id: &str,
) -> Result<(Vec<u8>, u32), String> {
    let mut client = AudioPipelineClient::connect(grpc_url.to_string())
        .await
        .map_err(|e| format!("failed to connect gRPC at {grpc_url}: {e}"))?;

    let mut stream = client
        .stream_audio(AudioRequest {
            trace_id: trace_id.to_string(),
            audio_id: audio_id.to_string(),
        })
        .await
        .map_err(|e| format!("gRPC StreamAudio failed: {e}"))?
        .into_inner();

    let mut pcm = Vec::new();
    let mut sample_rate = 22_050u32;

    while let Some(chunk) = stream
        .message()
        .await
        .map_err(|e| format!("gRPC StreamAudio read failed: {e}"))?
    {
        if chunk.sample_rate > 0 {
            sample_rate = chunk.sample_rate as u32;
        }
        pcm.extend_from_slice(&chunk.pcm_data);
    }

    Ok((pcm, sample_rate))
}
