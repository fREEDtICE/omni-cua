mod command_cli;

use omni_cua_failpoints::failpoints_enabled;
use omni_cua_protocol::{AtomOp, ModelProvider, PROTOCOL_VERSION};
use omni_cua_runtime::{
    NativeDesktopDeviceFactory, build_router, parse_model_config_toml, redact_secrets,
    serve_mcp_stdio,
};
use std::io::{self, Read, Write};
use std::process::ExitCode;
use std::sync::Arc;

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:7878";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("omni-cua {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--check-contract") => print_contract_summary(),
        Some("--redact-stdin") => redact_stdin(),
        Some("--validate-model-config") => validate_model_config_cmd(args.get(1)),
        Some("serve") => serve_cmd(&args[1..]),
        Some("mcp") => mcp_cmd(&args[1..]),
        Some("commands" | "skill" | "--emit" | "--session") => command_cli::run(&args),
        Some("--help") | Some("-h") | None => {
            println!("omni-cua — Cross-platform Computer Use core runtime");
            println!("Commands: omni-cua commands | skill NAME | --emit COMMAND [--json-stdin]");
            println!("Execute: omni-cua --session ID [--server URL] COMMAND [--json-stdin]");
            println!(
                "Usage: omni-cua [--version | --check-contract | --redact-stdin | \
                 --validate-model-config <toml> | serve [--bind <addr>] | mcp | --help]"
            );
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            ExitCode::from(2)
        }
    }
}

fn print_contract_summary() -> ExitCode {
    let payload = serde_json::json!({
        "binary": "omni-cua",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "atom_primitive_count": AtomOp::PRIMITIVE_COUNT,
        "atom_ops": AtomOp::ALL_OP_NAMES,
        "providers": [
            ModelProvider::Deepseek,
            ModelProvider::Qwen,
            ModelProvider::OpenaiCompatible,
        ],
        "failpoints_enabled": failpoints_enabled(),
    });
    match serde_json::to_string(&payload) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("failed serializing contract summary: {err}");
            ExitCode::FAILURE
        }
    }
}

fn redact_stdin() -> ExitCode {
    let mut buf = String::new();
    if let Err(err) = io::stdin().read_to_string(&mut buf) {
        eprintln!("failed reading stdin: {err}");
        return ExitCode::FAILURE;
    }
    print!("{}", redact_secrets(&buf, &[]));
    ExitCode::SUCCESS
}

fn validate_model_config_cmd(path: Option<&String>) -> ExitCode {
    let Some(path) = path else {
        eprintln!("missing TOML config path after --validate-model-config");
        return ExitCode::from(2);
    };
    let raw = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            eprintln!("failed reading '{path}': {err}");
            return ExitCode::FAILURE;
        }
    };
    match parse_model_config_toml(&raw) {
        Ok(cfg) => match serde_json::to_string(&cfg) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("failed serializing validated model config: {err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            eprintln!("{}", redact_secrets(&err.to_string(), &[]));
            ExitCode::FAILURE
        }
    }
}

fn serve_cmd(args: &[String]) -> ExitCode {
    let mut bind_addr = DEFAULT_BIND_ADDR.to_string();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--bind" => {
                let Some(val) = args.get(idx + 1) else {
                    eprintln!("missing address after --bind");
                    return ExitCode::from(2);
                };
                bind_addr = val.clone();
                idx += 2;
            }
            other => {
                eprintln!("unknown serve argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("failed creating async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    rt.block_on(async move {
        let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
            Ok(l) => l,
            Err(err) => {
                eprintln!("failed binding '{bind_addr}': {err}");
                return ExitCode::FAILURE;
            }
        };
        let local_addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(err) => {
                eprintln!("failed resolving local address: {err}");
                return ExitCode::FAILURE;
            }
        };
        println!("omni-cua listening on http://{local_addr}");
        let _ = io::stdout().flush();

        let router = build_router(Arc::new(NativeDesktopDeviceFactory));
        if let Err(err) = axum::serve(listener, router)
            .with_graceful_shutdown(shutdown_signal())
            .await
        {
            eprintln!("HTTP server error: {err}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    })
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn mcp_cmd(args: &[String]) -> ExitCode {
    if let Some(other) = args.first() {
        eprintln!("unknown mcp argument: {other}");
        return ExitCode::from(2);
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("failed creating async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    let result = rt.block_on(async move {
        if let Err(err) = serve_mcp_stdio(Arc::new(NativeDesktopDeviceFactory)).await {
            eprintln!("MCP server error: {err}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    });
    // Device cleanup has completed. A blocking stdio operation owned by Tokio
    // can outlive its cancelled future if the peer keeps the other pipe open.
    rt.shutdown_timeout(std::time::Duration::from_millis(200));
    result
}
