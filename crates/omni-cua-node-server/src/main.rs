use omni_cua_node_server::{health_payload, serve};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("omni-cua-node-server {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--health-check") => match serde_json::to_string(&health_payload()) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("failed serializing health payload: {err}");
                ExitCode::FAILURE
            }
        },
        Some("serve") => run_serve(&args[1..]),
        Some("--help") | Some("-h") | None => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            ExitCode::from(2)
        }
    }
}

fn print_usage() {
    println!("omni-cua-node-server — Remote DeviceNode server boundary");
    println!(
        "Usage: omni-cua-node-server [--version | --health-check | serve [--bind HOST:PORT] [--auth-token-env ENV_VAR] | --help]"
    );
}

fn run_serve(args: &[String]) -> ExitCode {
    let mut bind_addr = "127.0.0.1:8788".to_string();
    let mut token_env: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("missing address after --bind");
                    return ExitCode::from(2);
                };
                bind_addr = val.clone();
                i += 2;
            }
            "--auth-token-env" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("missing env var name after --auth-token-env");
                    return ExitCode::from(2);
                };
                token_env = Some(val.clone());
                i += 2;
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
            eprintln!("failed initializing tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    let result = rt.block_on(serve(&bind_addr, token_env.as_deref()));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("omni-cua-node-server serve failed: {err}");
            ExitCode::FAILURE
        }
    }
}
