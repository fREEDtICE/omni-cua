use omni_cua_failpoints::failpoints_enabled;
use omni_cua_protocol::{AtomOp, ModelProvider, PROTOCOL_VERSION};
use omni_cua_runtime::redact_secrets;
use std::io::{self, Read};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("omni-cua {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--check-contract") => {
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
        Some("--redact-stdin") => {
            let mut buf = String::new();
            if let Err(err) = io::stdin().read_to_string(&mut buf) {
                eprintln!("failed reading stdin: {err}");
                return ExitCode::FAILURE;
            }
            print!("{}", redact_secrets(&buf, &[]));
            ExitCode::SUCCESS
        }
        Some("--help") | Some("-h") | None => {
            println!("omni-cua — Cross-platform Computer Use core runtime");
            println!("Usage: omni-cua [--version | --check-contract | --redact-stdin | --help]");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            ExitCode::from(2)
        }
    }
}
