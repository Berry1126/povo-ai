mod server;
mod session;

use std::io::{self, Write};
use std::path::PathBuf;

use povo_core::{ActionType, AuthChallenge, PovoAiChatRequest, PovoClient};

use crate::server::HarnessMode;
use crate::session::{
    build_client, generate_device_id, persist_client_session, resolve_session_path, save_session,
    SessionData, DEFAULT_APP_VERSION, DEFAULT_USER_AGENT,
};

fn print_help() {
    println!(
        "\
povo-ai — Povo AI CLI & OpenAI-compatible HTTP server (backed by povo-core)

USAGE:
    povo-ai [OPTIONS] <COMMAND>

GLOBAL OPTIONS:
    --session-file <PATH>   Path to session JSON (default: ~/.povo-ai/session.json)
    --token <JWT>           Override povo x-auth JWT token
    --base-url <URL>        Override aistore API base URL
    -h, --help              Print help

COMMANDS:
    login [--email <EMAIL>] [--phone <PHONE>] [--token <JWT>] [--device-id <HEX>]
    landing [--refresh-session]
    models
    history
    chat <PROMPT> [--model <ID>] [--context-id <ID>] [--feature-id <ID>]
                  [--search-web] [--deep-research] [--ephemeral] [--stream] [--json]
    serve [--host 127.0.0.1] [--port 8765] [--mode <auto|stateless>]"
    );
}

fn prompt_line(label: &str) -> String {
    print!("{label}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line.trim().to_string()
}

fn next_arg(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    if *idx + 1 >= args.len() {
        return Err(format!("missing value for {flag}"));
    }
    *idx += 1;
    Ok(args[*idx].clone())
}

fn run_login(
    args: &[String],
    session_path: PathBuf,
    global_token: Option<String>,
) -> Result<(), String> {
    let mut email: Option<String> = None;
    let mut phone: Option<String> = None;
    let mut token = global_token;
    let mut device_id: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--email" => email = Some(next_arg(args, &mut i, "--email")?),
            "--phone" => phone = Some(next_arg(args, &mut i, "--phone")?),
            "--token" => token = Some(next_arg(args, &mut i, "--token")?),
            "--device-id" => device_id = Some(next_arg(args, &mut i, "--device-id")?),
            other => return Err(format!("unknown login option: {other}")),
        }
        i += 1;
    }

    let dev_id = device_id.unwrap_or_else(generate_device_id);
    if let Some(tok) = token {
        let sess = SessionData {
            auth_token: tok.clone(),
            device_id: dev_id.clone(),
            app_version: DEFAULT_APP_VERSION.to_string(),
            ai_refresh_token: None,
            ai_session_cookie: None,
            ai_refresh_cookie: None,
            ai_meta_cookie: None,
        };
        save_session(&session_path, &sess).map_err(|e| e.to_string())?;
        let client = PovoClient::new(dev_id, DEFAULT_APP_VERSION.to_string());
        client.set_user_agent(DEFAULT_USER_AGENT.to_string());
        client.set_auth_token(tok);
        let _ = client.ai_landing_json(true);
        persist_client_session(&session_path, &client);
        println!(
            "Saved token to {}{}",
            session_path.display(),
            if client.ai_refresh_cookie().is_some() {
                " (30-day Povo AI session cookie captured)"
            } else {
                ""
            }
        );
        return Ok(());
    }

    let email_val = email.unwrap_or_else(|| prompt_line("povo email: "));
    if email_val.is_empty() {
        return Err("email is required".to_string());
    }
    let client = PovoClient::new(dev_id.clone(), DEFAULT_APP_VERSION.to_string());
    client.set_user_agent(DEFAULT_USER_AGENT.to_string());

    let actions = client
        .request_login_action(Some(email_val.clone()), None, None, None)
        .map_err(|e| e.to_string())?;
    let mut email_auth = None;
    let mut mobile_auth = None;

    for act in actions.actions {
        match act.action_type {
            ActionType::EmailOtp => {
                let otp = client
                    .send_email_otp(email_val.clone())
                    .map_err(|e| e.to_string())?;
                let code = prompt_line("Email OTP code: ");
                email_auth = Some(AuthChallenge {
                    auth_id: otp.auth_id,
                    otp_code: code,
                    device_id: dev_id.clone(),
                });
            }
            ActionType::LoginOtp => {
                let phone_val = phone
                    .clone()
                    .unwrap_or_else(|| prompt_line("Phone number (without +81): "));
                let otp = client
                    .send_mobile_otp("81".to_string(), phone_val)
                    .map_err(|e| e.to_string())?;
                let code = prompt_line("SMS OTP code: ");
                mobile_auth = Some(AuthChallenge {
                    auth_id: otp.auth_id,
                    otp_code: code,
                    device_id: dev_id.clone(),
                });
            }
            ActionType::RegisterOtp => {
                return Err("account requires registration OTP, which is not supported".to_string());
            }
        }
    }

    let tok = client
        .login(email_auth, mobile_auth)
        .map_err(|e| e.to_string())?;
    save_session(
        &session_path,
        &SessionData {
            auth_token: tok.auth_token,
            device_id: dev_id,
            app_version: DEFAULT_APP_VERSION.to_string(),
            ai_refresh_token: None,
            ai_session_cookie: None,
            ai_refresh_cookie: None,
            ai_meta_cookie: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let _ = client.ai_landing_json(true);
    persist_client_session(&session_path, &client);
    println!(
        "Login succeeded. Session saved to {}{}",
        session_path.display(),
        if client.ai_refresh_cookie().is_some() {
            " (30-day Povo AI session cookie captured)"
        } else {
            ""
        }
    );
    Ok(())
}

fn pretty_print_json(raw: &str) {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        if let Ok(pretty) = serde_json::to_string_pretty(&val) {
            println!("{pretty}");
            return;
        }
    }
    println!("{raw}");
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.is_empty() || raw_args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }

    let mut session_file: Option<PathBuf> = None;
    let mut token_override: Option<String> = None;
    let mut base_url_override: Option<String> = None;
    let mut idx = 0;

    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "--session-file" => {
                session_file = Some(PathBuf::from(
                    next_arg(&raw_args, &mut idx, "--session-file").unwrap_or_else(|e| {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }),
                ));
            }
            "--token" => {
                token_override = Some(
                    next_arg(&raw_args, &mut idx, "--token").unwrap_or_else(|e| {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }),
                );
            }
            "--base-url" => {
                base_url_override = Some(
                    next_arg(&raw_args, &mut idx, "--base-url").unwrap_or_else(|e| {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }),
                );
            }
            _ => break,
        }
        idx += 1;
    }

    if idx >= raw_args.len() {
        print_help();
        std::process::exit(2);
    }

    let cmd = raw_args[idx].as_str();
    let rest = &raw_args[idx + 1..];
    let sess_path = resolve_session_path(session_file.as_deref());

    if cmd == "login" {
        if let Err(e) = run_login(rest, sess_path, token_override) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let client = build_client(
        &sess_path,
        token_override.as_deref(),
        base_url_override.as_deref(),
    );

    match cmd {
        "landing" => {
            let refresh = rest.iter().any(|a| a == "--refresh-session");
            match client.ai_landing_json(refresh) {
                Ok(raw) => {
                    persist_client_session(&sess_path, &client);
                    pretty_print_json(&raw);
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            }
        }
        "models" => match client.ai_landing_json(false) {
            Ok(raw) => {
                persist_client_session(&sess_path, &client);
                let val: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                let models = val
                    .get("supported_ai_models")
                    .cloned()
                    .unwrap_or(serde_json::Value::Array(vec![]));
                println!(
                    "{}",
                    serde_json::to_string_pretty(&models).unwrap_or_else(|_| "[]".to_string())
                );
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
        "history" => match client.ai_history_preview_json() {
            Ok(raw) => {
                persist_client_session(&sess_path, &client);
                pretty_print_json(&raw);
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
        "chat" => {
            let mut prompt: Option<String> = None;
            let mut model: Option<String> = None;
            let mut context_id: Option<String> = None;
            let mut feature_id: Option<String> = None;
            let mut search_web = false;
            let mut deep_research = false;
            let mut ephemeral = false;
            let mut stream = false;
            let mut as_json = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--model" => model = next_arg(rest, &mut i, "--model").ok(),
                    "--context-id" => context_id = next_arg(rest, &mut i, "--context-id").ok(),
                    "--feature-id" => feature_id = next_arg(rest, &mut i, "--feature-id").ok(),
                    "--search-web" => search_web = true,
                    "--deep-research" => deep_research = true,
                    "--ephemeral" => ephemeral = true,
                    "--stream" => stream = true,
                    "--json" => as_json = true,
                    other if !other.starts_with('-') && prompt.is_none() => {
                        prompt = Some(other.to_string());
                    }
                    other => {
                        eprintln!("unknown chat option: {other}");
                        std::process::exit(2);
                    }
                }
                i += 1;
            }
            let Some(prompt_text) = prompt else {
                eprintln!("error: chat requires <PROMPT>");
                std::process::exit(2);
            };
            let req = PovoAiChatRequest {
                prompt: prompt_text,
                model,
                context_id,
                feature_id,
                search_web,
                deep_research,
                conversation_type: None,
                request_type: None,
                ephemeral,
            };
            if stream {
                match client.ai_chat_stream(req, |chunk| {
                    if !chunk.delta.is_empty() {
                        print!("{}", chunk.delta);
                        let _ = io::stdout().flush();
                    }
                }) {
                    Ok(res) => {
                        persist_client_session(&sess_path, &client);
                        println!();
                        if let Some(ctx) = res.context_id {
                            eprintln!("[context_id: {ctx}]");
                        }
                    }
                    Err(e) => {
                        eprintln!("\nerror: {e}");
                        std::process::exit(1);
                    }
                }
            } else {
                match client.ai_chat(req) {
                    Ok(res) => {
                        persist_client_session(&sess_path, &client);
                        if as_json {
                            let usage = (res.prompt_tokens.is_some()
                                || res.completion_tokens.is_some()
                                || res.total_tokens.is_some())
                            .then(|| {
                                serde_json::json!({
                                    "prompt_tokens": res.prompt_tokens.unwrap_or(0),
                                    "completion_tokens": res.completion_tokens.unwrap_or(0),
                                    "total_tokens": res.total_tokens.unwrap_or(0),
                                })
                            });
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "text": res.text,
                                    "context_id": res.context_id,
                                    "message_id": res.message_id,
                                    "image_url": res.image_url,
                                    "status_code": res.status_code,
                                    "status_message": res.status_message,
                                    "request_id": res.request_id,
                                    "usage": usage,
                                }))
                                .unwrap_or_default()
                            );
                        } else {
                            println!("{}", res.text);
                            if let Some(ctx) = res.context_id {
                                eprintln!("\n[context_id: {ctx}]");
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("error: {e}");
                        std::process::exit(1);
                    }
                }
            }
        }
        "serve" => {
            let mut host = "127.0.0.1".to_string();
            let mut port: u16 = 8765;
            let mut mode = match std::env::var("POVO_AI_MODE")
                .ok()
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("stateless") => HarnessMode::Stateless,
                _ => HarnessMode::Auto,
            };
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--host" => {
                        host = next_arg(rest, &mut i, "--host").unwrap_or_else(|e| {
                            eprintln!("{e}");
                            std::process::exit(2);
                        });
                    }
                    "--port" => {
                        let p = next_arg(rest, &mut i, "--port").unwrap_or_else(|e| {
                            eprintln!("{e}");
                            std::process::exit(2);
                        });
                        port = p.parse().unwrap_or_else(|_| {
                            eprintln!("invalid port: {p}");
                            std::process::exit(2);
                        });
                    }
                    "--mode" => {
                        let m = next_arg(rest, &mut i, "--mode").unwrap_or_else(|e| {
                            eprintln!("{e}");
                            std::process::exit(2);
                        });
                        mode = match m.trim().to_ascii_lowercase().as_str() {
                            "auto" => HarnessMode::Auto,
                            "stateless" => HarnessMode::Stateless,
                            other => {
                                eprintln!("invalid mode: {other} (expected 'auto' or 'stateless')");
                                std::process::exit(2);
                            }
                        };
                    }
                    other => {
                        eprintln!("unknown serve option: {other}");
                        std::process::exit(2);
                    }
                }
                i += 1;
            }
            if let Err(e) = server::serve(client, &host, port, Some(sess_path), mode) {
                eprintln!("server error: {e}");
                std::process::exit(1);
            }
        }
        other => {
            eprintln!("unknown command: {other}");
            print_help();
            std::process::exit(2);
        }
    }
}
