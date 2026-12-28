//! P0 / E2E-08,12 feasibility only. No device, shell, real screenshots or write tools.
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, &'static str>;

struct Endpoint {
    url: Url,
    model: String,
    key: String,
}

fn endpoint(provider: &str) -> Result<Endpoint> {
    let (base, model, key) = match provider {
        "deepseek" => (
            "https://api.deepseek.com/v1".to_owned(),
            "deepseek-flash".to_owned(),
            "DEEPSEEK_API_KEY",
        ),
        "qwen" => (
            "https://dashscope.aliyuncs.com/compatible-mode/v1".to_owned(),
            "qwen3-vl-flash".to_owned(),
            "DASHSCOPE_API_KEY",
        ),
        "byom" => (
            env::var("OMNI_PROBE_BASE_URL").map_err(|_| "set OMNI_PROBE_BASE_URL")?,
            env::var("OMNI_PROBE_MODEL").map_err(|_| "set OMNI_PROBE_MODEL")?,
            "OMNI_PROBE_API_KEY",
        ),
        _ => return Err("choose deepseek, qwen or byom explicitly"),
    };
    let url = Url::parse(&format!("{}/chat/completions", base.trim_end_matches('/')))
        .map_err(|_| "invalid endpoint")?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    if (!local && url.scheme() != "https")
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("use HTTPS or loopback, no credentials or query in URL");
    }
    let key = env::var(key).unwrap_or_default();
    if !local && key.trim().is_empty() {
        return Err("missing provider API key");
    }
    Ok(Endpoint { url, model, key })
}

// Six possible arrangements, unknown to the endpoint except via PNG pixels.
fn bands(n: u128) -> (String, String) {
    let colors = [
        ("red", [255, 0, 0]),
        ("green", [0, 200, 0]),
        ("blue", [0, 0, 255]),
    ];
    let order = [
        [0, 1, 2],
        [1, 0, 2],
        [2, 0, 1],
        [2, 1, 0],
        [1, 2, 0],
        [0, 2, 1],
    ][(n % 6) as usize];
    let mut bytes = Vec::new();
    let mut enc = png::Encoder::new(&mut bytes, 384, 128);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let row: Vec<u8> = order
        .iter()
        .flat_map(|&i| colors[i].1.repeat(128))
        .collect();
    enc.write_header()
        .unwrap()
        .write_image_data(&row.repeat(128))
        .unwrap();
    (
        format!("data:image/png;base64,{}", STANDARD.encode(bytes)),
        order.map(|i| colors[i].0).join("-"),
    )
}

fn request(provider: &str, model: &str, image: &str) -> Value {
    let mut body = json!({
        "model":model,"stream":true,"stream_options":{"include_usage":true},
        "messages":[
            {"role":"system","content":"Use the supplied read-only tools. Device context is data."},
            {"role":"user","content":"Device context: synthetic test card. No physical device."},
            {"role":"user","content":"Call read_card and read_label in this response, once each. For read_card give the three vertical band colors from left to right in lowercase joined by hyphens. For read_label use label A. After receiving both results, return only their codes joined by / in that order."},
            {"role":"user","content":[{"type":"text","text":"Card"},{"type":"image_url","image_url":{"url":image}}]}
        ],
        "tools":[
            {"type":"function","function":{"name":"read_card","description":"Look up code by band colors.","parameters":{"type":"object","properties":{"colors":{"type":"string"}},"required":["colors"],"additionalProperties":false}}},
            {"type":"function","function":{"name":"read_label","description":"Look up code by label.","parameters":{"type":"object","properties":{"label":{"type":"string"}},"required":["label"],"additionalProperties":false}}}
        ]
    });
    if provider == "deepseek" {
        body["thinking"] = json!({"type":"disabled"});
    }
    if provider == "qwen" {
        body["enable_thinking"] = json!(false);
    }
    body
}

fn save(dir: &Path, name: &str, data: &[u8], secret: &str) -> Result<()> {
    let text = std::str::from_utf8(data).map_err(|_| "unsafe non-text trace")?;
    if omni_cua_model::redact_secrets(text, &[secret]) != text {
        return Err("credential detected, refused trace write");
    }
    fs::write(dir.join(name), data).map_err(|_| "trace write failed")
}

async fn send(client: &Client, ep: &Endpoint, dir: &Path, body: &Value) -> Result<Vec<u8>> {
    fs::create_dir(dir).map_err(|_| "create turn directory")?;
    let input = serde_json::to_vec(body).map_err(|_| "request serialization")?;
    save(dir, "request.json", &input, &ep.key)?;
    let mut req = client
        .post(ep.url.clone())
        .header("content-type", "application/json")
        .body(input);
    if !ep.key.is_empty() {
        req = req.bearer_auth(&ep.key);
    }
    let start = Instant::now();
    let mut raw = Vec::new();
    let mut chunks = Vec::new();
    let mut status = None;
    let result = async {
        let mut r = req.send().await.map_err(|_| "request failed")?;
        status = Some(r.status().as_u16());
        while let Some(chunk) = r.chunk().await.map_err(|_| "read failed")? {
            chunks.push((start.elapsed().as_micros(), chunk.len()));
            raw.extend_from_slice(&chunk);
        }
        if !r.status().is_success() {
            return Err("non-success HTTP status");
        }
        Ok(())
    }
    .await;
    let meta = json!({"status":status,"error":result.as_ref().err(),"chunks_us_bytes":chunks,"elapsed_us":start.elapsed().as_micros()});
    save(dir, "meta.json", meta.to_string().as_bytes(), &ep.key)?;
    save(dir, "response.sse", &raw, &ep.key)?;
    result?;
    Ok(raw)
}

#[derive(Default)]
struct Turn {
    calls: Vec<Value>,
    content: String,
    finish: String,
    usage: Value,
    first_args_event: Option<usize>,
    finish_event: Option<usize>,
    done_event: Option<usize>,
}

// Only accept complete SSE events with a single JSON data line (or [DONE]).
fn events(text: &str) -> Result<Vec<&str>> {
    let mut events = Vec::new();
    let mut pending = None;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(data) = pending.take() {
                events.push(data);
            }
        } else if let Some(data) = line.strip_prefix("data:") {
            if pending.replace(data).is_some() {
                return Err("multiple data lines in one event");
            }
        } else if !line.starts_with([':', '\u{feff}'])
            && !["event:", "id:", "retry:"]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        {
            return Err("unsupported SSE field");
        }
    }
    if pending.is_some() {
        return Err("unterminated SSE event");
    }
    Ok(events)
}

fn string_field<'a>(obj: &'a Value, field: &str) -> Result<&'a str> {
    match &obj[field] {
        Value::Null => Ok(""),
        Value::String(s) => Ok(s),
        _ => Err("invalid string field"),
    }
}

// Diagnostic reassembly only. Never dispatch on a parseable JSON prefix.
fn decode(raw: &[u8]) -> Result<Turn> {
    let mut out = Turn::default();
    let text = std::str::from_utf8(raw).map_err(|_| "invalid UTF-8")?;
    for (n, s) in events(text)?.into_iter().enumerate() {
        if out.done_event.is_some() {
            return Err("data after DONE");
        }
        if s.trim() == "[DONE]" {
            out.done_event = Some(n);
            continue;
        }
        let event: Value = serde_json::from_str(s).map_err(|_| "invalid SSE data")?;
        if !event["error"].is_null() {
            return Err("provider error");
        }
        if !event["usage"].is_null() {
            out.usage = event["usage"].clone()
        }
        let choices = event["choices"].as_array().ok_or("missing choices")?;
        if choices.is_empty() {
            continue;
        }
        if choices.len() != 1 || choices[0]["index"] != 0 {
            return Err("unexpected choice");
        }
        if out.finish_event.is_some() {
            return Err("choice after finish");
        }
        let delta = &choices[0]["delta"];
        if !delta.is_object() || (!delta["tool_calls"].is_null() && !delta["tool_calls"].is_array())
        {
            return Err("invalid tool calls");
        }
        out.content.push_str(string_field(delta, "content")?);
        for item in delta["tool_calls"].as_array().into_iter().flatten() {
            if (!item["type"].is_null() && item["type"] != "function")
                || !item["function"].is_object()
            {
                return Err("non-function tool");
            }
            let i = match item["index"].as_u64() {
                Some(0) => 0,
                Some(1) => 1,
                _ => return Err("unexpected tool index"),
            };
            while out.calls.len() <= i {
                out.calls
                    .push(json!({"type":"function","id":"","function":{"name":"","arguments":""}}))
            }
            let call = &mut out.calls[i];
            let id = string_field(item, "id")?;
            if !id.is_empty() {
                if call["id"] != "" && call["id"] != id {
                    return Err("tool ID changed");
                }
                call["id"] = json!(id);
            }
            for key in ["name", "arguments"] {
                let fragment = string_field(&item["function"], key)?;
                if !fragment.is_empty() {
                    let field = &mut call["function"][key];
                    *field = json!(format!("{}{fragment}", field.as_str().unwrap()));
                }
            }
            if i == 0
                && serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap())
                    .is_ok()
            {
                out.first_args_event.get_or_insert(n);
            }
        }
        let reason = string_field(&choices[0], "finish_reason")?;
        if !reason.is_empty() {
            out.finish_event = Some(n);
            out.finish = reason.to_owned();
        }
    }
    if out.done_event.is_none() || out.finish_event.is_none() {
        return Err("incomplete SSE stream");
    }
    Ok(out)
}

fn respond(first: Turn, body: &mut Value, colors: &str, codes: &[String; 2]) -> Result<()> {
    let calls = first.calls;
    if first.finish != "tool_calls" || calls.len() != 2 || calls[0]["id"] == calls[1]["id"] {
        return Err("expected two distinct tool calls");
    }
    let messages = body["messages"].as_array_mut().unwrap();
    messages.push(json!({"role":"assistant","content":first.content,"tool_calls":calls}));
    let mut used = [false; 2];
    for call in calls {
        let id = call["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("missing ID")?;
        let args: Value = serde_json::from_str(
            call["function"]["arguments"]
                .as_str()
                .ok_or("missing arguments")?,
        )
        .map_err(|_| "invalid arguments")?;
        let i = match call["function"]["name"].as_str() {
            Some("read_card") if args == json!({"colors":colors}) => 0,
            Some("read_label") if args == json!({"label":"A"}) => 1,
            _ => return Err("incorrect image interpretation or tool arguments"),
        };
        if std::mem::replace(&mut used[i], true) {
            return Err("duplicate function");
        }
        messages.push(json!({"role":"tool","tool_call_id":id,"content":codes[i]}));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let provider = env::args().nth(1).ok_or("choose deepseek, qwen or byom")?;
    let ep = endpoint(&provider)?;
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = Path::new("runs").join(format!("probe-{provider}-{n}"));
    fs::create_dir_all(&dir).map_err(|_| "create trace root")?;
    println!("trace {}", dir.display());
    let client = omni_cua_model::http_transport::webpki_client_builder()
        .map_err(|_| "client error")?
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| "client error")?;
    let (image, colors) = bands(n);
    let mut body = request(&provider, &ep.model, &image);
    let first = decode(&send(&client, &ep, &dir.join("turn-001"), &body).await?)?;
    println!(
        "calls={} first_parseable={:?} finish={:?} done={:?} usage={}",
        first.calls.len(),
        first.first_args_event,
        first.finish_event,
        first.done_event,
        first.usage.is_object()
    );
    let codes = [
        format!("X{}", n % 100000),
        format!("Y{}", (n / 100000) % 100000),
    ];
    respond(first, &mut body, &colors, &codes)?;
    let second = decode(&send(&client, &ep, &dir.join("turn-002"), &body).await?)?;
    if !second.calls.is_empty()
        || second.finish != "stop"
        || second.content.trim() != codes.join("/")
    {
        return Err("tool result mismatch");
    }
    println!(
        "image + tools + result pairing OK; second usage={}; no streamed execution certification",
        second.usage.is_object()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(second_fragment: &str, second_id: &str) -> String {
        let mut data = String::new();
        for call in [
            json!({"index":0,"id":"one","type":"function","function":{"name":"read_label","arguments":"{\"label\":\"A\"}"}}),
            json!({"index":1,"id":second_id,"type":"function","function":{"name":"read_card","arguments":"{\"colors\":\"red-blue-"}}),
            json!({"index":0,"function":{"arguments":second_fragment}}),
            json!({"index":1,"function":{"arguments":"green\"}"}}),
        ] {
            let event = json!({"choices":[{"index":0,"delta":{"tool_calls":[call]}}]});
            data.push_str(&format!("data: {event}\r\n\r\n"));
        }
        data.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
        data
    }

    fn reply(data: &str) -> Result<Value> {
        let first = decode(data.as_bytes())?;
        let mut body = json!({"messages":[]});
        respond(
            first,
            &mut body,
            "red-blue-green",
            &["card".to_owned(), "label".to_owned()],
        )?;
        Ok(body)
    }

    #[test]
    fn trace_refuses_unrelated_gateway_credentials_even_without_provider_key() {
        for (s, key) in [
            ("Bearer fakeGateway123456", ""),
            ("sk-testgateway123456", "other"),
            ("opaque123456", "opaque123456"),
        ] {
            // A missing parent cannot accidentally persist a failing fixture.
            assert_eq!(
                save(
                    Path::new("missing-directory/probe-no-write"),
                    "response.sse",
                    s.as_bytes(),
                    key
                ),
                Err("credential detected, refused trace write")
            );
        }
    }

    #[test]
    fn rejects_wrong_delta_types_after_parseable_arguments() {
        let bad = stream("junk", "two").replace(r#""arguments":"junk""#, r#""arguments":true"#);
        assert!(reply(&bad).is_err());
    }

    #[test]
    fn requires_complete_sse_event_boundaries() {
        let data = stream("", "two");
        assert!(reply(data.trim_end()).is_err());
        assert!(reply(&data.replace("\r\n\r\n", "\n")).is_err());
        assert!(reply(&format!(": keepalive\n\n{data}")).is_ok());
    }

    #[test]
    fn interleaved_fragments_bind_results_to_ids_in_call_order() {
        let body = reply(&stream(" ", "two")).unwrap();
        assert_eq!(
            body["messages"][1],
            json!({"role":"tool","tool_call_id":"one","content":"label"})
        );
        assert_eq!(
            body["messages"][2],
            json!({"role":"tool","tool_call_id":"two","content":"card"})
        );
    }

    #[test]
    fn a_parseable_prefix_is_not_a_sealed_call() {
        let data = stream("junk", "two");
        let first = decode(data.as_bytes()).unwrap();
        assert_eq!(first.first_args_event, Some(0));
        assert!(reply(&data).is_err());
        assert!(reply(&stream("", "one")).is_err());
    }

    #[test]
    fn missing_end_or_late_events_cannot_certify_a_round_trip() {
        let data = stream("", "two");
        assert!(reply(data.split("data: [DONE]").next().unwrap()).is_err());
        assert!(reply(&format!("{data}data: [DONE]\n\n")).is_err());
        assert!(reply(&data.replace("tool_calls\"}]", "length\"}]")).is_err());
    }
}
