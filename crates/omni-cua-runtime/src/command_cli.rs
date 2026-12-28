//! The session and server are CLI options. Tool arguments cannot override either.
use omni_cua_runtime::commands::{commands, compile, read_skill, submit};
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    process::ExitCode,
};

const INPUT_LIMIT: u64 = 1_048_576;

pub(super) fn run(argv: &[String]) -> ExitCode {
    match dispatch(argv) {
        Ok(body) => {
            println!("{body}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(argv: &[String]) -> Result<String, &'static str> {
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    let (session, server, command) = match args.as_slice() {
        ["commands"] => {
            return serde_json::to_string(&commands()).map_err(|_| "cannot serialize commands");
        }
        ["skill", name] => {
            // include_str! preserves the checkout's line endings, including CRLF on Windows.
            return read_skill(name)
                .map(|text| text.replace("\r\n", "\n"))
                .ok_or("unknown skill");
        }
        ["--emit", tail @ ..] => (None, "", tail),
        ["--session", id, "--server", server, tail @ ..] => (Some(*id), *server, tail),
        ["--session", id, tail @ ..] => (Some(*id), "http://127.0.0.1:7878", tail),
        _ => {
            return Err(
                "use commands, skill NAME, --emit COMMAND or --session ID [--server URL] COMMAND",
            );
        }
    };
    let catalog = commands();
    let (name, params) = match command {
        ["tool", name, tail @ ..] if catalog.iter().any(|c| c.name == *name) => (*name, tail),
        _ => catalog
            .iter()
            .find_map(|item| {
                let words: Vec<_> = item.cli.split_whitespace().collect();
                command
                    .strip_prefix(words.as_slice())
                    .map(|rest| (item.name, rest))
            })
            .ok_or("unknown command; run omni-cua commands")?,
    };
    let args = parameters(name, params)?;
    let plan = compile(name, args)?;
    if let Some(id) = session {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "runtime unavailable")?;
        let response = rt.block_on(submit(server, id, plan))?;
        serde_json::to_string(&response).map_err(|_| "cannot serialize response")
    } else {
        serde_json::to_string(&plan).map_err(|_| "cannot serialize batch")
    }
}

fn parameters(name: &str, params: &[&str]) -> Result<Value, &'static str> {
    match params {
        ["--json-stdin"] => {
            let mut bytes = Vec::new();
            io::stdin()
                .take(INPUT_LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "cannot read JSON")?;
            if bytes.len() as u64 > INPUT_LIMIT {
                return Err("command input exceeds 1 MiB");
            }
            omni_cua_runtime::commands::arguments(
                std::str::from_utf8(&bytes).map_err(|_| "invalid UTF-8")?,
            )
        }
        ["app", id] if name == "os_open" => Ok(json!({"target":{"kind":"app_id","value":id}})),
        ["url", url] if name == "os_open" => Ok(json!({"target":{"kind":"url","value":url}})),
        _ => flags(params),
    }
}

fn flags(params: &[&str]) -> Result<Value, &'static str> {
    let mut obj = serde_json::Map::new();
    let mut tokens = params.iter();
    while let Some(flag) = tokens.next() {
        let key = flag
            .strip_prefix("--")
            .ok_or("expected --field value or --json-stdin")?
            .replace('-', "_");
        let value = tokens.next().ok_or("missing argument")?;
        let parsed = match key.as_str() {
            "from" | "to" if !value.starts_with('[') => {
                omni_cua_runtime::commands::arguments(&format!("[{value}]"))
                    .map_err(|_| "expected x,y")?
            }
            "text" | "query" | "button" | "app_id" => json!(value),
            "key" if !value.starts_with('{') => json!(value),
            _ => omni_cua_runtime::commands::arguments(value)?,
        };
        if obj.insert(key, parsed).is_some() {
            return Err("duplicate option");
        }
    }
    Ok(Value::Object(obj))
}
