//! Speech, images and video from the services in Settings (OpenAI-compatible, MiMo, Ark, MiniMax). The server runs
//! these for `reel speech|image|video`, so the agent gets files, never the API keys.

use std::{
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::{Service, Services};

/// The body of `POST /__ctl/generate`.
#[derive(Debug, Deserialize)]
pub struct GenerateRequest {
    pub project: String,
    /// `speech`, `image` or `video`.
    pub kind: String,
    pub prompt: String,
    /// Where to write, relative to the project; default `assets/<kind>-<time>.<ext>`.
    #[serde(default)]
    pub out: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub seconds: Option<String>,
    /// Video only: the first frame, relative to the project (or absolute).
    #[serde(default)]
    pub image: Option<String>,
}

/// Video jobs run for minutes; past this the service is not going to answer.
const VIDEO_DEADLINE: Duration = Duration::from_secs(30 * 60);
const VIDEO_POLL: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 10_000 });
/// Largest response read into memory: a long 1080p clip fits.
const MAX_BYTES: u64 = 1 << 30;

/// Generate what `request` asks for and write it into `project_dir`. Returns the file.
pub fn generate(
    services: &Services,
    request: &GenerateRequest,
    project_dir: &Path,
) -> Result<PathBuf> {
    if request.prompt.trim().is_empty() {
        bail!("the prompt is empty");
    }
    let service = match request.kind.as_str() {
        "speech" => &services.speech,
        "image" => &services.image,
        "video" => &services.video,
        other => bail!("unknown kind {other}: use speech, image or video"),
    };
    if service.url.trim().is_empty() {
        bail!(
            "the {} service is not set up: the person can add it in Settings → Generation services",
            request.kind
        );
    }
    let api = Api::new(service);
    let (bytes, ext) = match request.kind.as_str() {
        "speech" => {
            let bytes = api.speech(request)?;
            let ext = audio_ext(&bytes);
            (bytes, ext)
        }
        "image" => {
            let bytes = api.image(request)?;
            let ext = image_ext(&bytes);
            (bytes, ext)
        }
        _ => {
            let first = match &request.image {
                Some(image) => {
                    let path = project_dir.join(image);
                    Some(fs::read(&path).with_context(|| format!("reading {}", path.display()))?)
                }
                None => None,
            };
            (api.video(request, first.as_deref())?, "mp4")
        }
    };
    let file = out_path(project_dir, request, ext);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&file, bytes).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

fn out_path(project_dir: &Path, request: &GenerateRequest, ext: &str) -> PathBuf {
    match &request.out {
        // Same rule as `reel render -o`: absolute paths are taken as given.
        Some(out) => project_dir.join(out),
        None => {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            project_dir
                .join("assets")
                .join(format!("{}-{stamp}.{ext}", request.kind))
        }
    }
}

/// WAV or MP3 from the first bytes: Qwen only sends WAV.
fn audio_ext(bytes: &[u8]) -> &'static str {
    if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        "wav"
    } else {
        "mp3"
    }
}

/// PNG, JPEG or WebP from the first bytes; services differ in what they send.
fn image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        "jpg"
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "png"
    }
}

fn image_mime(ext: &str) -> &'static str {
    match ext {
        "jpg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    }
}

/// An image inline, as Ark and MiniMax take a first frame.
fn data_uri(image: &[u8]) -> String {
    format!(
        "data:{};base64,{}",
        image_mime(image_ext(image)),
        base64::engine::general_purpose::STANDARD.encode(image)
    )
}

struct Api<'a> {
    base: String,
    service: &'a Service,
    agent: ureq::Agent,
}

impl<'a> Api<'a> {
    fn new(service: &'a Service) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(600)))
            .build()
            .into();
        let base = service.url.trim().trim_end_matches('/');
        // H3's paths start at the site root (`/v2/...`); a pasted `.../v1` is tolerated.
        let base = match service.provider() {
            "h3" | "fish" => base.strip_suffix("/v1").unwrap_or(base),
            _ => base,
        };
        Self {
            base: base.to_string(),
            service,
            agent,
        }
    }

    /// `body` with `model` added when one is set; without it the service picks its default.
    fn with_model(&self, mut body: Value) -> Value {
        let model = self.service.model.trim();
        if !model.is_empty() {
            body["model"] = json!(model);
        }
        body
    }

    fn post(&self, path: &str, body: &Value) -> Result<ureq::http::Response<ureq::Body>> {
        let key = self.service.api_key.trim();
        let request = self.agent.post(format!("{}{path}", self.base));
        let request = if self.service.provider() == "doubao" {
            // Doubao speech: the key and the model (its "resource id") go in their own headers.
            let id = format!("lumireel-{}", rand::random::<u64>());
            let request = request
                .header("X-Api-Key", key)
                .header("X-Api-Request-Id", id);
            // Audio generation (/tts/create) takes the model in the body instead.
            if path == "/tts/create" {
                request
            } else {
                request.header("X-Api-Resource-Id", self.service.model.trim())
            }
        } else {
            request.header("Authorization", format!("Bearer {key}"))
        };
        // Fish Audio takes the model in a header; without one it bills a legacy model.
        let model = self.service.model.trim();
        let request = if self.service.provider() == "fish" && !model.is_empty() {
            request.header("model", model)
        } else {
            request
        };
        let response = request
            .send_json(body)
            .with_context(|| format!("calling {}{path}", self.base))?;
        check(response, path)
    }

    fn get(&self, url: &str) -> Result<ureq::http::Response<ureq::Body>> {
        let mut request = self.agent.get(url);
        // Only our own service gets the key: a download link may point anywhere.
        if url.starts_with(&self.base) {
            request = request.header(
                "Authorization",
                format!("Bearer {}", self.service.api_key.trim()),
            );
        }
        let response = request.call().with_context(|| format!("calling {url}"))?;
        check(response, url)
    }

    fn speech(&self, request: &GenerateRequest) -> Result<Vec<u8>> {
        match self.service.provider() {
            "mimo" => {}
            "qwen" => return self.qwen_speech(request),
            "doubao" => return self.doubao_speech(request),
            "fish" => {
                // The voice is a Fish Audio voice model id; none uses the default voice.
                let mut body = json!({ "text": request.prompt, "format": "mp3" });
                if let Some(voice) = &request.voice {
                    body["reference_id"] = json!(voice);
                }
                return bytes(self.post("/v1/tts", &body)?);
            }
            _ => {
                let body = self.with_model(json!({
                    "input": request.prompt,
                    "voice": request.voice.as_deref().unwrap_or("alloy"),
                    "response_format": "mp3",
                }));
                return bytes(self.post("/audio/speech", &body)?);
            }
        }
        // MiMo speaks the assistant message of a chat completion and sends base64 back.
        let mut audio = json!({ "format": "mp3" });
        if let Some(voice) = &request.voice {
            audio["voice"] = json!(voice);
        }
        let body = self.with_model(json!({
            "messages": [{ "role": "assistant", "content": request.prompt }],
            "audio": audio,
        }));
        let answer = self.post_json("/chat/completions", &body)?;
        let Some(data) = answer["choices"][0]["message"]["audio"]["data"].as_str() else {
            bail!(
                "the speech service answered without audio: {}",
                snippet(&answer.to_string())
            )
        };
        // Some gateways prefix a data URI.
        let data = data.rsplit(',').next().unwrap_or(data);
        base64::engine::general_purpose::STANDARD
            .decode(data.trim())
            .context("the speech service sent bad base64")
    }

    /// Qwen TTS on Alibaba Model Studio (DashScope): answers a link to a WAV.
    fn qwen_speech(&self, request: &GenerateRequest) -> Result<Vec<u8>> {
        let body = self.with_model(json!({
            "input": {
                "text": request.prompt,
                "voice": request.voice.as_deref().unwrap_or("Cherry"),
            },
        }));
        let answer = self.post_json("/services/aigc/multimodal-generation/generation", &body)?;
        let audio = &answer["output"]["audio"];
        match (audio["url"].as_str(), audio["data"].as_str()) {
            (Some(url), _) if !url.is_empty() => bytes(self.get(url)?),
            (_, Some(data)) if !data.is_empty() => base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .context("the speech service sent bad base64"),
            _ => bail!(
                "the speech service answered without audio: {}",
                snippet(&answer.to_string())
            ),
        }
    }

    /// Doubao TTS: answers JSON objects one after another, each with a base64 piece of audio.
    fn doubao_speech(&self, request: &GenerateRequest) -> Result<Vec<u8>> {
        let speaker = request
            .voice
            .as_deref()
            .unwrap_or("zh_female_vv_uranus_bigtts");
        if self.service.model.trim().starts_with("seed-audio") {
            // Audio generation model: one JSON answer with the whole clip in base64.
            let body = self.with_model(json!({
                "text_prompt": request.prompt,
                "references": [{ "speaker": speaker }],
                "audio_config": { "format": "mp3", "sample_rate": 44100 },
            }));
            let answer = self.post_json("/tts/create", &body)?;
            if let Some(code) = answer["code"]
                .as_i64()
                .filter(|c| ![0, 20000000].contains(c))
            {
                bail!(
                    "the speech service answered error {code}: {}",
                    answer["message"].as_str().unwrap_or_default()
                );
            }
            let Some(data) = answer["audio"].as_str().filter(|d| !d.is_empty()) else {
                bail!(
                    "the speech service answered without audio: {}",
                    snippet(&answer.to_string())
                )
            };
            return base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .context("the speech service sent bad base64");
        }
        let body = json!({
            "user": { "uid": "lumireel" },
            "req_params": {
                "text": request.prompt,
                "speaker": speaker,
                "audio_params": { "format": "mp3", "sample_rate": 24000 },
            },
        });
        let answer = bytes(self.post("/tts/unidirectional", &body)?)?;
        doubao_audio(&answer)
    }

    /// OpenAI `/images/generations` (also Volcengine Ark, SiliconFlow), or MiniMax.
    fn image(&self, request: &GenerateRequest) -> Result<Vec<u8>> {
        let minimax = self.service.provider() == "minimax";
        let mut body = self.with_model(json!({ "prompt": request.prompt }));
        if minimax {
            body["response_format"] = json!("base64");
        } else {
            body["n"] = json!(1);
        }
        if let Some(size) = &request.size {
            match dimensions(size) {
                Some((width, height)) if minimax => {
                    body["width"] = json!(width);
                    body["height"] = json!(height);
                }
                _ if minimax => {}
                _ => body["size"] = json!(size),
            }
        }
        let answer = if minimax {
            self.post_json("/image_generation", &body)?
        } else {
            self.post_json("/images/generations", &body)?
        };
        let data = answer["data"][0]["b64_json"]
            .as_str()
            .or(answer["data"]["image_base64"][0].as_str());
        if let Some(data) = data {
            return base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .context("the image service sent bad base64");
        }
        // SiliconFlow answers `images` instead of `data`.
        let url = answer["data"][0]["url"]
            .as_str()
            .or(answer["images"][0]["url"].as_str());
        if let Some(url) = url {
            return bytes(self.get(url)?);
        }
        bail!(
            "the image service answered without an image: {}",
            snippet(&answer.to_string())
        )
    }

    /// MiniMax-H3 through a relay's task API: 768P, 4–15 s.
    fn h3_video(&self, request: &GenerateRequest, first: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut content = vec![json!({ "type": "text", "text": request.prompt })];
        if let Some(image) = first {
            // No role: H3 takes an image without one as the first frame.
            content.push(json!({ "type": "image_url", "image_url": { "url": data_uri(image) } }));
        }
        let seconds: u32 = match &request.seconds {
            Some(s) => s
                .trim()
                .parse()
                .with_context(|| format!("--seconds {s} is not a whole number"))?,
            None => 5,
        };
        const RATIOS: &[&str] = &["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"];
        let ratio = match request.size.as_deref().and_then(dimensions) {
            Some((w, h)) if first.is_none() => {
                let gcd = gcd(w, h);
                let ratio = format!("{}:{}", w / gcd, h / gcd);
                if RATIOS.contains(&ratio.as_str()) {
                    ratio
                } else {
                    "adaptive".into()
                }
            }
            _ => "adaptive".into(),
        };
        let body = self.with_model(json!({
            "content": content,
            "resolution": "768P",
            "duration": seconds.clamp(4, 15),
            "ratio": ratio,
            "context_ir_enabled": false,
            "aigc_watermark": false,
        }));
        let id = job_id(&self.post_json("/v2/video_generation", &body)?, "task_id")?;
        let job = self.wait(&format!("{}/v2/query/video_generation/{id}", self.base))?;
        bytes(self.get(&download_url(&job["task"]["content"]["url"])?)?)
    }

    /// Start the job, wait for it, then download the clip.
    fn video(&self, request: &GenerateRequest, first: Option<&[u8]>) -> Result<Vec<u8>> {
        let provider = self.service.provider();
        if provider == "h3" {
            return self.h3_video(request, first);
        }
        let mut body = self.with_model(match provider {
            "ark" => json!({ "content": [{ "type": "text", "text": request.prompt }] }),
            _ => json!({ "prompt": request.prompt }),
        });
        match (provider, first) {
            ("ark", Some(image)) => {
                body["content"].as_array_mut().unwrap().push(
                    json!({ "type": "image_url", "image_url": { "url": data_uri(image) }, "role": "first_frame" }),
                );
                // A first frame brings its own shape.
                body["ratio"] = json!("adaptive");
            }
            ("minimax", Some(image)) => body["first_frame_image"] = json!(data_uri(image)),
            _ => {}
        }
        if let Some(size) = &request.size {
            match (provider, dimensions(size)) {
                ("ark", Some((width, height))) => {
                    let gcd = gcd(width, height);
                    if first.is_none() {
                        body["ratio"] = json!(format!("{}:{}", width / gcd, height / gcd));
                    }
                    body["resolution"] = json!(format!("{}p", width.min(height)));
                }
                ("minimax", Some((width, height))) => {
                    body["resolution"] = json!(format!("{}P", width.min(height)));
                }
                ("ark" | "minimax", None) => {}
                _ => body["size"] = json!(size),
            }
        }
        if let Some(seconds) = &request.seconds {
            body["seconds"] = json!(seconds);
            if provider != "openai" {
                let seconds: u32 = seconds
                    .trim()
                    .parse()
                    .with_context(|| format!("--seconds {seconds} is not a whole number"))?;
                body.as_object_mut().unwrap().remove("seconds");
                body["duration"] = json!(seconds);
            }
        }
        match provider {
            "ark" => {
                let path = "/contents/generations/tasks";
                let id = job_id(&self.post_json(path, &body)?, "id")?;
                let job = self.wait(&format!("{}{path}/{id}", self.base))?;
                bytes(self.get(&download_url(&job["content"]["video_url"])?)?)
            }
            "minimax" => {
                let id = job_id(&self.post_json("/video_generation", &body)?, "task_id")?;
                let job = self.wait(&format!(
                    "{}/query/video_generation?task_id={id}",
                    self.base
                ))?;
                let file = job_id(&job, "file_id")?;
                let found =
                    self.get_json(&format!("{}/files/retrieve?file_id={file}", self.base))?;
                bytes(self.get(&download_url(&found["file"]["download_url"])?)?)
            }
            _ => {
                let answer = match first {
                    Some(image) => self.post_form("/videos", &body, image)?,
                    None => self.post_json("/videos", &body)?,
                };
                let id = job_id(&answer, "id")?;
                self.wait(&format!("{}/videos/{id}", self.base))?;
                bytes(self.get(&format!("{}/videos/{id}/content", self.base))?)
            }
        }
    }

    /// Poll a job until it finishes; returns its last state.
    fn wait(&self, url: &str) -> Result<Value> {
        let started = Instant::now();
        loop {
            let job = self.get_json(url)?;
            // H3 nests the job under `task`.
            let status = job["status"].as_str().or(job["task"]["status"].as_str());
            match status.unwrap_or_default() {
                "completed" | "succeeded" | "Success" => return Ok(job),
                "failed" | "cancelled" | "expired" | "Fail" => bail!(
                    "the video job failed: {}",
                    job["error"]["message"]
                        .as_str()
                        .or(job["task"]["error"]["message"].as_str())
                        .or(job["base_resp"]["status_msg"].as_str())
                        .unwrap_or("no reason given")
                ),
                _ if started.elapsed() > VIDEO_DEADLINE => {
                    bail!("the video job did not finish in 30 minutes: {url}")
                }
                _ => thread::sleep(VIDEO_POLL),
            }
        }
    }

    fn get_json(&self, url: &str) -> Result<Value> {
        minimax_ok(self.get(url)?.body_mut().read_json()?)
    }

    fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        minimax_ok(self.post(path, body)?.body_mut().read_json()?)
    }

    /// OpenAI `/videos` with a first frame: `body`'s fields as form fields plus `input_reference`.
    fn post_form(&self, path: &str, body: &Value, image: &[u8]) -> Result<Value> {
        let boundary = format!("lumireel{:016x}", rand::random::<u64>());
        let mut form = Vec::new();
        for (name, value) in body.as_object().into_iter().flatten() {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_string);
            form.extend(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                    .as_bytes(),
            );
        }
        let ext = image_ext(image);
        form.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"input_reference\"; filename=\"first.{ext}\"\r\nContent-Type: {}\r\n\r\n",
                image_mime(ext)
            )
            .as_bytes(),
        );
        form.extend(image);
        form.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        let response = self
            .agent
            .post(format!("{}{path}", self.base))
            .header(
                "Authorization",
                format!("Bearer {}", self.service.api_key.trim()),
            )
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .send(&form[..])
            .with_context(|| format!("calling {}{path}", self.base))?;
        minimax_ok(check(response, path)?.body_mut().read_json()?)
    }
}

/// Join the audio pieces of a Doubao answer; code 0 is a piece, 20000000 the end.
fn doubao_audio(answer: &[u8]) -> Result<Vec<u8>> {
    let mut audio = Vec::new();
    for piece in serde_json::Deserializer::from_slice(answer).into_iter::<Value>() {
        let piece = piece.context("the speech service sent bad JSON")?;
        match piece["code"].as_i64().unwrap_or(0) {
            0 | 20000000 => {}
            code => bail!(
                "the speech service answered error {code}: {}",
                piece["message"].as_str().unwrap_or_default()
            ),
        }
        if let Some(data) = piece["data"].as_str().filter(|d| !d.is_empty()) {
            audio.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(data.trim())
                    .context("the speech service sent bad base64")?,
            );
        }
    }
    if audio.is_empty() {
        bail!("the speech service answered without audio");
    }
    Ok(audio)
}

/// A job or file id, which MiniMax sends as a string or a number.
fn job_id(answer: &Value, key: &str) -> Result<String> {
    match &answer[key] {
        Value::String(id) => Ok(id.clone()),
        Value::Number(id) => Ok(id.to_string()),
        _ => bail!(
            "the video service answered without {key}: {}",
            snippet(&answer.to_string())
        ),
    }
}

/// MiniMax reports errors in `base_resp` with HTTP 200.
fn minimax_ok(answer: Value) -> Result<Value> {
    match answer["base_resp"]["status_code"].as_i64() {
        Some(code) if code != 0 => bail!(
            "the service answered error {code}: {}",
            answer["base_resp"]["status_msg"]
                .as_str()
                .unwrap_or_default()
        ),
        _ => Ok(answer),
    }
}

fn download_url(url: &Value) -> Result<String> {
    url.as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("the video job finished without a download link"))
}

/// `1280x720` → (1280, 720); `None` for sizes like `auto` that only OpenAI takes.
fn dimensions(size: &str) -> Option<(u32, u32)> {
    size.split_once(['x', 'X', '*'])
        .and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?)))
        .filter(|&(w, h)| w > 0 && h > 0)
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn check(
    mut response: ureq::http::Response<ureq::Body>,
    what: &str,
) -> Result<ureq::http::Response<ureq::Body>> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let text = response.body_mut().read_to_string().unwrap_or_default();
    bail!("{what} answered HTTP {status}: {}", snippet(&text))
}

fn bytes(mut response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>> {
    Ok(response
        .body_mut()
        .with_config()
        .limit(MAX_BYTES)
        .read_to_vec()?)
}

/// Enough of an error body to explain it, never a whole page.
fn snippet(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(400) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::{Response, Server};

    /// A fake OpenAI-compatible service: answers each path the way the real API does.
    fn fake_service() -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let authed = request.headers().iter().any(|h| {
                    (h.field.equiv("Authorization") && h.value.as_str() == "Bearer k")
                        || (h.field.equiv("X-Api-Key") && h.value.as_str() == "k")
                });
                let resource = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("X-Api-Resource-Id"))
                    .map(|h| h.value.to_string());
                let model = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("model"))
                    .map(|h| h.value.to_string());
                let response = match (authed, request.url()) {
                    (_, file) if file.starts_with("/file/") => {
                        Response::from_data(file.as_bytes().to_vec())
                    }
                    (false, _) => Response::from_string("no key").with_status_code(401),
                    (_, "/mimo/chat/completions") => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["messages"][0]["content"], "hello");
                        assert_eq!(body["audio"]["format"], "mp3");
                        let mp3 = base64::engine::general_purpose::STANDARD.encode(b"ID3mimo");
                        Response::from_string(
                            json!({"choices": [{"message": {"audio": {"data": mp3}}}]}).to_string(),
                        )
                    }
                    (_, "/v1/audio/speech") => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["model"], "tts");
                        Response::from_data(b"ID3audio".to_vec())
                    }
                    (_, "/fish/v1/tts") => {
                        assert_eq!(model.as_deref(), Some("s3-pro"));
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["text"], "hello");
                        assert!(body.get("model").is_none());
                        Response::from_data(b"ID3fish".to_vec())
                    }
                    (_, "/v1/images/generations") => {
                        let png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNGdata");
                        Response::from_string(json!({"data": [{"b64_json": png}]}).to_string())
                    }
                    (_, "/v1/videos") => {
                        Response::from_string(json!({"id": "v1", "status": "queued"}).to_string())
                    }
                    (_, "/v1/videos/v1") => Response::from_string(
                        json!({"id": "v1", "status": "completed"}).to_string(),
                    ),
                    (_, "/v1/videos/v1/content") => Response::from_data(b"mp4data".to_vec()),
                    (_, "/qwen/services/aigc/multimodal-generation/generation") => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["input"]["voice"], "Cherry");
                        let url = format!("http://127.0.0.1:{port}/file/qwen.wav");
                        Response::from_string(json!({"output": {"audio": {"url": url}}}).to_string())
                    }
                    (_, "/doubao/tts/create") => {
                        assert_eq!(resource, None);
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["model"], "seed-audio-1.0");
                        assert_eq!(body["text_prompt"], "hello");
                        assert_eq!(body["references"][0]["speaker"], "zh_female_vv_uranus_bigtts");
                        let audio = base64::engine::general_purpose::STANDARD.encode(b"ID3seed");
                        Response::from_string(json!({"code": 0, "audio": audio}).to_string())
                    }
                    (_, "/doubao/tts/unidirectional") => {
                        assert_eq!(resource.as_deref(), Some("seed-tts-2.0"));
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["req_params"]["text"], "hello");
                        let b64 = |d: &[u8]| base64::engine::general_purpose::STANDARD.encode(d);
                        Response::from_string(format!(
                            "{}{}{}",
                            json!({"code": 0, "data": b64(b"ID3")}),
                            json!({"code": 0, "data": b64(b"dou")}),
                            json!({"code": 20000000, "message": "OK", "data": null}),
                        ))
                    }
                    (_, "/mm/image_generation") => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["width"], 1280);
                        let jpg = base64::engine::general_purpose::STANDARD.encode(b"\xFF\xD8mm");
                        let answer = json!({"data": {"image_base64": [jpg]}, "base_resp": {"status_code": 0}});
                        Response::from_string(answer.to_string())
                    }
                    (_, "/ark/contents/generations/tasks") if body.contains("first_frame") => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["ratio"], "adaptive");
                        let url = body["content"][1]["image_url"]["url"].as_str().unwrap();
                        assert!(url.starts_with("data:image/png;base64,"), "{url}");
                        Response::from_string(json!({"id": "cgt-1"}).to_string())
                    }
                    (_, "/ark/contents/generations/tasks") => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["ratio"], "16:9");
                        assert_eq!(body["resolution"], "720p");
                        assert_eq!(body["duration"], 5);
                        Response::from_string(json!({"id": "cgt-1"}).to_string())
                    }
                    (_, "/ark/contents/generations/tasks/cgt-1") => Response::from_string(
                        json!({"status": "succeeded", "content": {"video_url": format!("http://127.0.0.1:{port}/file/ark.mp4")}}).to_string(),
                    ),
                    (_, "/h3/v2/video_generation") => {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["model"], "MiniMax-H3");
                        assert_eq!(body["content"][0]["text"], "hello");
                        assert_eq!(body["duration"], 4, "H3 renders at least 4 s");
                        assert_eq!(body["ratio"], "9:16");
                        assert_eq!(body["resolution"], "768P");
                        Response::from_string(json!({"task_id": "t9", "status": "queued"}).to_string())
                    }
                    (_, "/h3/v2/query/video_generation/t9") => Response::from_string(
                        json!({"task": {"status": "succeeded", "content": {"url": format!("http://127.0.0.1:{port}/file/h3.mp4")}}}).to_string(),
                    ),
                    (_, "/mm/video_generation") if body.contains("bad") => Response::from_string(
                        json!({"base_resp": {"status_code": 1008, "status_msg": "insufficient balance"}}).to_string(),
                    ),
                    (_, "/mm/video_generation") => Response::from_string(
                        json!({"task_id": "t1", "base_resp": {"status_code": 0}}).to_string(),
                    ),
                    (_, "/mm/query/video_generation?task_id=t1") => Response::from_string(
                        json!({"status": "Success", "file_id": "f1"}).to_string(),
                    ),
                    (_, "/mm/files/retrieve?file_id=f1") => Response::from_string(
                        json!({"file": {"download_url": format!("http://127.0.0.1:{port}/file/mm.mp4")}}).to_string(),
                    ),
                    _ => Response::from_string("nope").with_status_code(404),
                };
                let _ = request.respond(response);
            }
        });
        format!("http://127.0.0.1:{port}/v1/")
    }

    fn request(kind: &str, out: Option<&str>) -> GenerateRequest {
        GenerateRequest {
            project: "p".into(),
            kind: kind.into(),
            prompt: "hello".into(),
            out: out.map(str::to_string),
            voice: None,
            size: None,
            seconds: None,
            image: None,
        }
    }

    #[test]
    fn generates_each_kind_into_the_project() {
        let url = fake_service();
        let service = |model: &str| Service {
            provider: "openai".into(),
            url: url.clone(),
            api_key: "k".into(),
            model: model.into(),
        };
        let services = Services {
            speech: service("tts"),
            image: service(""),
            video: service(""),
            spare: Vec::new(),
        };
        let dir = std::env::temp_dir().join(format!("lumireel-generate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let speech = generate(&services, &request("speech", Some("assets/hi.mp3")), &dir).unwrap();
        assert_eq!(speech, dir.join("assets/hi.mp3"));
        assert_eq!(fs::read(&speech).unwrap(), b"ID3audio");

        let image = generate(&services, &request("image", None), &dir).unwrap();
        assert_eq!(image.extension().unwrap(), "png");
        assert_eq!(fs::read(&image).unwrap(), b"\x89PNGdata");

        let video = generate(&services, &request("video", Some("v.mp4")), &dir).unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"mp4data");

        let mut unset = services.clone();
        unset.video.url.clear();
        let error = generate(&unset, &request("video", None), &dir).unwrap_err();
        assert!(error.to_string().contains("not set up"));

        let mut chat_only = services.clone();
        chat_only.speech.url = url.replace("/v1/", "/mimo");
        chat_only.speech.provider = "mimo".into();
        let speech = generate(&chat_only, &request("speech", Some("m.mp3")), &dir).unwrap();
        assert_eq!(fs::read(&speech).unwrap(), b"ID3mimo");

        let mut qwen = services.clone();
        qwen.speech.url = url.replace("/v1/", "/qwen");
        qwen.speech.provider = "qwen".into();
        let speech = generate(&qwen, &request("speech", Some("q.wav")), &dir).unwrap();
        assert_eq!(fs::read(&speech).unwrap(), b"/file/qwen.wav");

        let mut fish = services.clone();
        fish.speech.url = url.replace("/v1/", "/fish/v1");
        fish.speech.provider = "fish".into();
        fish.speech.model = "s3-pro".into();
        let speech = generate(&fish, &request("speech", Some("f.mp3")), &dir).unwrap();
        assert_eq!(fs::read(&speech).unwrap(), b"ID3fish");

        let mut doubao = services.clone();
        doubao.speech.url = url.replace("/v1/", "/doubao");
        doubao.speech.provider = "doubao".into();
        doubao.speech.model = "seed-tts-2.0".into();
        let speech = generate(&doubao, &request("speech", None), &dir).unwrap();
        assert_eq!(speech.extension().unwrap(), "mp3");
        assert_eq!(fs::read(&speech).unwrap(), b"ID3dou");
        doubao.speech.model = "seed-audio-1.0".into();
        let speech = generate(&doubao, &request("speech", Some("s.mp3")), &dir).unwrap();
        assert_eq!(fs::read(&speech).unwrap(), b"ID3seed");

        let mut other = services.clone();
        for service in [&mut other.image, &mut other.video] {
            service.url = url.replace("/v1/", "/mm");
            service.provider = "minimax".into();
        }
        let mut sized = request("image", None);
        sized.size = Some("1280x720".into());
        let image = generate(&other, &sized, &dir).unwrap();
        assert_eq!(fs::read(&image).unwrap(), b"\xFF\xD8mm");
        let video = generate(&other, &request("video", Some("mm.mp4")), &dir).unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"/file/mm.mp4");
        let mut bad = request("video", None);
        bad.prompt = "bad".into();
        // MiniMax sends errors in base_resp with HTTP 200.
        let error = generate(&other, &bad, &dir).unwrap_err();
        assert!(
            error.to_string().contains("insufficient balance"),
            "{error}"
        );

        other.video.url = url.replace("/v1/", "/ark");
        other.video.provider = "ark".into();
        let mut ark = request("video", Some("ark.mp4"));
        ark.size = Some("1280x720".into());
        ark.seconds = Some("5".into());
        let video = generate(&other, &ark, &dir).unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"/file/ark.mp4");
        fs::write(dir.join("first.png"), b"\x89PNGframe").unwrap();
        ark.image = Some("first.png".into());
        let video = generate(&other, &ark, &dir).unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"/file/ark.mp4");
        // OpenAI takes the frame as a multipart upload.
        let mut openai = request("video", Some("o.mp4"));
        openai.image = Some("first.png".into());
        let video = generate(&services, &openai, &dir).unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"mp4data");

        let mut h3 = services.clone();
        h3.video.url = url.replace("/v1/", "/h3/v1");
        h3.video.provider = "h3".into();
        h3.video.model = "MiniMax-H3".into();
        let mut tall = request("video", Some("h3.mp4"));
        tall.size = Some("720x1280".into());
        tall.seconds = Some("2".into());
        let video = generate(&h3, &tall, &dir).unwrap();
        assert_eq!(fs::read(&video).unwrap(), b"/file/h3.mp4");

        let mut wrong_key = services.clone();
        wrong_key.speech.api_key = "x".into();
        let error = generate(&wrong_key, &request("speech", None), &dir).unwrap_err();
        assert!(error.to_string().contains("401"), "{error}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn guesses_the_provider_of_old_configs() {
        let service = |url: &str| Service {
            url: url.into(),
            ..Service::default()
        };
        assert_eq!(
            service("https://token-plan-cn.xiaomimimo.com/v1").provider(),
            "mimo"
        );
        assert_eq!(
            service("https://ark.cn-beijing.volces.com/api/v3").provider(),
            "ark"
        );
        assert_eq!(service("https://api.minimaxi.com/v1").provider(), "minimax");
        assert_eq!(service("https://api.openai.com/v1").provider(), "openai");
        assert_eq!(
            service("https://openspeech.bytedance.com/api/v3").provider(),
            "doubao"
        );
        assert_eq!(
            service("https://dashscope.aliyuncs.com/api/v1").provider(),
            "qwen"
        );
    }

    #[test]
    fn reports_doubao_errors() {
        let error = doubao_audio(br#"{"code":45000001,"message":"bad speaker"}"#).unwrap_err();
        assert!(error.to_string().contains("bad speaker"), "{error}");
    }

    #[test]
    fn knows_image_formats() {
        assert_eq!(image_ext(b"\xFF\xD8\xFFjpeg"), "jpg");
        assert_eq!(image_ext(b"RIFF\0\0\0\0WEBPVP8 "), "webp");
        assert_eq!(image_ext(b"\x89PNG\r\n"), "png");
        assert_eq!(audio_ext(b"RIFF\0\0\0\0WAVEfmt "), "wav");
        assert_eq!(audio_ext(b"ID3\x04"), "mp3");
    }
}
