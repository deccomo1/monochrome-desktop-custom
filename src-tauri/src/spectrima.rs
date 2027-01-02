use serde::{Deserialize, Serialize};
use std::time::Duration;

const API_ROOT: &str = "https://api.spectrima.org/api";

#[derive(Serialize)]
pub struct SpectrimaPlay {
    url: String,
    rid: Option<String>,
    quality: Option<String>,
    lossless: Option<bool>,
    source: Option<String>,
    exp: Option<i64>,
}

#[derive(Deserialize)]
struct SpectrimaReply {
    url: Option<String>,
    rid: Option<String>,
    quality: Option<String>,
    lossless: Option<bool>,
    source: Option<String>,
    exp: Option<i64>,
}

// Spectrima rejects browser/WebView origins, so the play request goes through the
// desktop process without an Origin header. Audio is shielded by our media proxy.
#[tauri::command]
pub async fn spectrima_play(id: String, quality: String) -> Result<SpectrimaPlay, String> {
    let mut url = reqwest::Url::parse(&format!("{API_ROOT}/v2/play")).map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid url".to_string())?
        .push(&id);
    let q = match quality.as_str() {
        "low" => "low",
        "high" => "high",
        _ => "lossless",
    };
    url.query_pairs_mut().append_pair("q", q);

    let client = reqwest::Client::builder()
        .user_agent(concat!("MonochromeDesktop/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Play failed: {e}"))?;

    let status = response.status();
    if !status.is_success() {
        return Err(format!("Play failed: {}", status.as_u16()));
    }

    let body = response
        .text()
        .await
        .map_err(|e| format!("Play failed: {e}"))?;
    let reply: SpectrimaReply =
        serde_json::from_str(&body).map_err(|e| format!("Play failed: {e}"))?;
    let url = reply.url.unwrap_or_default();
    if url.is_empty() {
        return Err("Play failed: 404".into());
    }

    Ok(SpectrimaPlay {
        url,
        rid: reply.rid,
        quality: reply.quality,
        lossless: reply.lossless,
        source: reply.source,
        exp: reply.exp,
    })
}
