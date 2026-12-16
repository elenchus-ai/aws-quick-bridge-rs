//! 命令行接口（供无头或终端场景与 GPUI 桌面端并行使用）。

use crate::config::{
    DEFAULT_HOST, DEFAULT_PORT, THINKING_EFFORTS, load_config, remove_account, remove_all_accounts,
    rotate_api_key, save_config,
};
use crate::gateway::ccswitch::{
    APPS, CLAUDE_DESKTOP_APP, detect_lan_ip, endpoint_for, import_link,
};
use crate::gateway::start_server;
use crate::login::{ManualCallback, start_browser_sign_in};
use crate::pool::AccountPool;
use crate::qbs;
use crate::upstream::{TurnInput, UpstreamSession, chat};
use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::io::BufRead;
use tokio::sync::watch;

#[derive(Parser, Debug)]
#[command(
    name = "aws-quick-bridge-rs",
    version,
    about = "Amazon Quick (QuickWork) bridge in Rust with multi-account pool, Anthropic/OpenAI gateway, CC Switch & GPUI"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// 启动 GPUI 桌面控制中心（不传子命令时的默认行为）
    Gui,
    /// 在终端前台启动本地 HTTP 网关
    Serve {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
    },
    /// 登录 Amazon Quick 账号并加入账号池
    Login {
        /// 输出登录链接，等待浏览器或手动回调
        #[arg(long, visible_alias = "no-browser")]
        no_open: bool,
    },
    /// 查看网关状态、API Key、全部账号与额度
    Status,
    /// 列出或管理多账号池中的账号
    Accounts {
        /// 按邮箱 / account_id / key 设置主账号
        #[arg(long)]
        primary: Option<String>,
        /// 按邮箱 / account_id / key 移除账号
        #[arg(long)]
        remove: Option<String>,
    },
    /// 导入账号凭据
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// 发送极简探测请求并输出上游 resolved_model_id（如 us.anthropic.claude-opus-5-5）
    Probe {
        #[arg(default_value = "smart")]
        models: Vec<String>,
        /// 指定思考档位，支持逗号分隔。默认沿用网关设置。
        #[arg(
            long,
            value_name = "LEVEL",
            value_delimiter = ',',
            value_parser = clap::builder::PossibleValuesParser::new(
                std::iter::once("auto").chain(THINKING_EFFORTS.iter().copied()),
            ),
        )]
        thinking_effort: Vec<String>,
    },
    /// 输出或直接打开 CC Switch 导入深链
    Ccswitch {
        #[arg(long)]
        open: bool,
        /// 指定客户端（如 claude-desktop），可用逗号分隔
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        url: Option<String>,
        /// 导入预设模型（Claude Desktop 自动发现网关提供的模型）
        #[arg(long, default_value = "smart")]
        model: String,
        #[arg(long)]
        lan: bool,
    },
    /// 查看或重置本地网关 API Key
    Key {
        #[arg(long)]
        new: bool,
    },
    /// 移除本地保存的账号凭据（不传参数时清除全部账号）
    Logout { account: Option<String> },
}

#[derive(Subcommand, Debug)]
pub enum AccountCommand {
    /// 从文件或标准输入导入 Bridge、Magpie 或 JSONL 凭据
    Import {
        /// 凭据文件路径，使用 - 从标准输入读取
        file: std::path::PathBuf,
        /// 更新账号池中身份相同的记录
        #[arg(long)]
        overwrite: bool,
    },
}

fn display_base(host: &str, port: u16) -> String {
    let h = if host == "0.0.0.0" || host == "::" {
        "127.0.0.1"
    } else {
        host
    };
    format!("http://{h}:{port}")
}

pub async fn run_cli(cli: Cli) -> Result<()> {
    let cmd = cli.command.unwrap_or(Command::Gui);
    match cmd {
        Command::Gui => bail!("GUI should be launched from main()"),
        Command::Serve { host, port } => {
            let pool = AccountPool::load()?;
            let cfg = pool.config();
            let h = host.unwrap_or_else(|| {
                if cfg.host.is_empty() {
                    DEFAULT_HOST.to_string()
                } else {
                    cfg.host.clone()
                }
            });
            let p = port.unwrap_or(if cfg.port == 0 {
                DEFAULT_PORT
            } else {
                cfg.port
            });
            let mut srv = start_server(pool.clone(), &h, p).await?;
            let at = display_base(&h, srv.addr.port());
            let snap = pool.snapshot();
            println!("aws-quick-bridge-rs listening on http://{}", srv.addr);
            println!("  key:      {}", cfg.api_key);
            println!("  accounts: {} configured", snap.accounts.len());
            println!(
                "  Claude Code   {}   (Anthropic Messages)",
                endpoint_for("claude", &at)
            );
            println!(
                "  Claude Desktop {}   (Anthropic Messages)",
                endpoint_for(CLAUDE_DESKTOP_APP, &at)
            );
            println!(
                "  Codex         {}   (OpenAI Responses)",
                endpoint_for("codex", &at)
            );
            println!(
                "  OpenCode      {}   (OpenAI Chat Completions)",
                endpoint_for("opencode", &at)
            );
            if h == "0.0.0.0"
                && let Some(ip) = detect_lan_ip()
            {
                println!("  LAN URL:      http://{ip}:{}", srv.addr.port());
            }

            let mut rx = pool.subscribe();
            let (mut last_seq, _) = pool.logs_since(0);
            let pool_log = pool.clone();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                    let (next_seq, entries) = pool_log.logs_since(last_seq);
                    for entry in entries {
                        println!(
                            "{} [{}] {}",
                            entry.timestamp.to_rfc3339(),
                            entry.api,
                            entry.message
                        );
                    }
                    last_seq = next_seq;
                }
            });

            tokio::signal::ctrl_c().await?;
            srv.stop();
            tokio::task::spawn_blocking(move || pool.flush_request_stats()).await?;
            Ok(())
        }
        Command::Login { no_open } => {
            let pool = AccountPool::load()?;
            let settings = pool.settings();
            let handle = start_browser_sign_in(&settings).await?;
            let submitter = handle.submitter();
            println!(
                "Open this Amazon Quick sign-in link in a browser.\n\n  {}\n",
                handle.login_url
            );
            println!("If the browser cannot open a local callback, paste its full address here.");
            if !no_open && open::that(&handle.start_url).is_err() {
                eprintln!("Could not open the browser. Copy the link above to continue.");
            }

            let (input, mut pasted_urls) = tokio::sync::mpsc::channel::<String>(1);
            // A dedicated thread lets Ctrl-C or the browser complete sign-in while stdin blocks.
            std::thread::spawn(move || {
                for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                    if input.blocking_send(line).is_err() {
                        break;
                    }
                }
            });
            let manual = tokio::spawn(async move {
                while let Some(url) = pasted_urls.recv().await {
                    match submitter.submit_callback(&url).await {
                        Ok(ManualCallback::Authorize(next)) => {
                            println!(
                                "\nOpen the authorization page, then paste its full callback address.\n\n  {next}\n"
                            );
                        }
                        Ok(ManualCallback::Completed) => break,
                        Err(error) => eprintln!("{error}"),
                    }
                }
            });

            let result = tokio::select! {
                result = handle.wait() => result,
                signal = tokio::signal::ctrl_c() => {
                    signal.map_err(anyhow::Error::from)
                        .and_then(|()| Err(anyhow::anyhow!("sign-in was cancelled")))
                }
            };
            manual.abort();
            let record = result?;
            let label = record.display_label();
            crate::account_import::AccountImporter::new(&pool)
                .import_verified(record)
                .await?;
            println!("Signed in as {label}.");
            Ok(())
        }
        Command::Status => {
            let pool = AccountPool::load()?;
            let cfg = pool.config();
            let settings = pool.settings();
            let at = display_base(&cfg.host, cfg.port);
            let up = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(2))
                .build()?
                .get(format!("{at}/health"))
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false);
            println!(
                "API:      {at}  ({})",
                if up { "running" } else { "not running" }
            );
            println!("Bind:     {}:{}", cfg.host, cfg.port);
            println!("Key:      {}", cfg.api_key);
            let snap = pool.snapshot();
            if snap.accounts.is_empty() {
                println!("Accounts: none (run `aws-quick-bridge-rs login`)");
                return Ok(());
            }
            println!("Accounts: {}", snap.accounts.len());
            for acc in snap.accounts {
                let mark = if acc.is_primary { "*" } else { " " };
                println!(
                    "  {mark} {} [{}] ({})",
                    acc.label,
                    acc.region,
                    if acc.enabled { "enabled" } else { "disabled" }
                );
                if let Ok(fresh) = pool.ensure_fresh(&acc.key, false).await {
                    match qbs::usage(&fresh, &settings).await {
                        Ok(u) => {
                            println!("      Plan: {}", u.plan);
                            for w in u.windows {
                                println!("      {}: {}", w.name, w.display);
                            }
                        }
                        Err(e) => println!("      Quota: unavailable ({})", e.message),
                    }
                }
            }
            Ok(())
        }
        Command::Accounts { primary, remove } => {
            let pool = AccountPool::load()?;
            if let Some(target) = remove {
                let snap = pool.snapshot();
                let key = snap
                    .accounts
                    .iter()
                    .find(|a| a.key == target || a.label == target)
                    .map(|a| a.key.clone())
                    .unwrap_or(target);
                pool.delete_account(&key)?;
                println!("Removed account.");
                return Ok(());
            }
            if let Some(target) = primary {
                let snap = pool.snapshot();
                let key = snap
                    .accounts
                    .iter()
                    .find(|a| a.key == target || a.label == target)
                    .map(|a| a.key.clone())
                    .ok_or_else(|| anyhow::anyhow!("account not found: {target}"))?;
                pool.set_primary(&key)?;
                println!("Primary account updated.");
                return Ok(());
            }
            let snap = pool.snapshot();
            for acc in snap.accounts {
                println!(
                    "{} {} | {} | enabled={}",
                    if acc.is_primary { "*" } else { "-" },
                    acc.label,
                    acc.region,
                    acc.enabled
                );
            }
            Ok(())
        }
        Command::Account {
            command: AccountCommand::Import { file, overwrite },
        } => {
            use crate::account_import::AccountImporter;

            let preview = tokio::task::spawn_blocking(move || {
                if file.as_os_str() == "-" {
                    AccountImporter::preview_reader(std::io::stdin().lock())
                } else {
                    AccountImporter::preview_file(&file)
                }
            })
            .await??;
            if preview.ready == 0 && preview.failed.is_empty() {
                bail!("账号数据没有条目");
            }
            let pool = AccountPool::load()?;
            let importer = AccountImporter::new(&pool);
            let prepared = importer.prepare(preview, overwrite).await;
            let report = match importer.commit(&prepared, overwrite) {
                Ok(report) => report,
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    importer.commit(&prepared, overwrite)?
                }
            };
            println!(
                "新增 {}，更新 {}，跳过 {}，失败 {}",
                report.added,
                report.updated,
                report.skipped,
                report.failed.len()
            );
            for (label, reason) in &report.failed {
                eprintln!("{label}：{reason}");
            }
            if !report.failed.is_empty() {
                bail!("部分账号未能导入");
            }
            Ok(())
        }
        Command::Probe {
            models,
            thinking_effort,
        } => {
            let pool = AccountPool::load()?;
            let cfg = pool.settings();
            let Some(picked) = pool.pick_account("", &std::collections::HashSet::new()) else {
                bail!("not signed in; run `aws-quick-bridge-rs login`");
            };
            let auth = pool
                .ensure_fresh(&picked.key(), false)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let session = UpstreamSession::from_auth(&auth, &cfg);
            let (_tx, cancel_rx) = watch::channel(false);
            let efforts = if thinking_effort.is_empty() {
                vec![cfg.thinking_effort.as_str()]
            } else {
                thinking_effort.iter().map(String::as_str).collect()
            };
            for model in models {
                for &effort in &efforts {
                    let label = if effort.is_empty() { "auto" } else { effort };
                    let input = TurnInput {
                        prompt: "hi".to_string(),
                        model: model.clone(),
                        thread_id: String::new(),
                        title: "probe".to_string(),
                        system_prompt: String::new(),
                        thinking_effort: if effort == "auto" {
                            String::new()
                        } else {
                            effort.to_owned()
                        },
                        web_search: false,
                        resume: false,
                        attachments: Vec::new(),
                    };
                    let res = chat(&session, &cfg, &input, cancel_rx.clone(), None)
                        .await
                        .map_err(|error| {
                            anyhow::anyhow!("probe {model} (effort={label}): {}", error.message)
                        })?;
                    println!(
                        "probe {model}: resolved_model_id={} (in={}, out={}, cached={}) effort={label}",
                        if res.usage.resolved_model_id.is_empty() {
                            "(none)"
                        } else {
                            &res.usage.resolved_model_id
                        },
                        res.usage.prompt,
                        res.usage.completion,
                        res.usage.cache_read,
                    );
                }
            }
            Ok(())
        }
        Command::Ccswitch {
            open: do_open,
            app,
            url,
            model,
            lan,
        } => {
            let cfg = load_config()?;
            let base = if let Some(u) = url {
                u
            } else if lan {
                let ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
                format!("http://{ip}:{}", cfg.port)
            } else {
                display_base(&cfg.host, cfg.port)
            };
            let list: Vec<String> = match app {
                Some(a) => a.split(',').map(|s| s.trim().to_string()).collect(),
                None => APPS.iter().map(|a| a.key.to_string()).collect(),
            };
            for item in list {
                let link = import_link(&item, &base, &cfg.api_key, &model, "Amazon Quick")?;
                println!("{item}:\n  {link}\n");
                if do_open {
                    let _ = open::that(&link);
                }
            }
            Ok(())
        }
        Command::Key { new } => {
            if new {
                let k = rotate_api_key()?;
                println!("{k}\nRestart serve and update client keys.");
            } else {
                let cfg = load_config()?;
                println!("{}", cfg.api_key);
            }
            Ok(())
        }
        Command::Logout { account } => {
            if let Some(a) = account {
                let _ = remove_account(&a)?;
                println!("Removed account {a}.");
            } else {
                remove_all_accounts()?;
                let cfg = load_config()?;
                save_config(&cfg)?;
                println!("All accounts removed on this computer.");
            }
            Ok(())
        }
    }
}
