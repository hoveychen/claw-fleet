//! `fleet loop` — a recurring prompt Fleet re-runs on an interval by spawning a
//! fresh detached session each time, so it survives the turn boundary.

use crate::commands::session::{inherit_context_maybe_scanning, resolve_session_id};
use crate::LoopCommands;

pub(crate) fn cmd_loop(action: LoopCommands, session: Option<&str>) {
    use claw_fleet_core::agent_loop;
    match action {
        LoopCommands::Fire { id, generation } => {
            // The detached timer body — blocks, sleeping until due and firing.
            agent_loop::run_timer_blocking(&id, generation);
        }
        LoopCommands::List { json } => {
            let loops = agent_loop::list();
            if json {
                println!("{}", serde_json::to_string_pretty(&loops).unwrap_or_default());
                return;
            }
            if loops.is_empty() {
                println!("no loops registered");
                return;
            }
            let now = now_ms_wall();
            // WHERE, like `fleet schedule list`: which project each iteration
            // runs in, without a hand-grep of ~/.fleet.
            println!(
                "{:<10}  {:<8}  {:<8}  {:<10}  {:<16}  TITLE / PROMPT",
                "ID", "EVERY", "DONE", "NEXT", "WHERE"
            );
            for l in loops {
                let cap = l
                    .max_iterations
                    .map(|m| format!("{}/{}", l.iterations_done, m))
                    .unwrap_or_else(|| l.iterations_done.to_string());
                let next = if l.is_due(now) {
                    "due".to_string()
                } else {
                    fmt_duration_ms(l.due_in_ms(now))
                };
                // The title is what the loop is *for*; fall back to the prompt
                // for records created before titles existed.
                let label = l.title.as_deref().unwrap_or(&l.prompt);
                let prompt = label.replace('\n', " ");
                let prompt = if prompt.chars().count() > 48 {
                    format!("{}…", prompt.chars().take(48).collect::<String>())
                } else {
                    prompt
                };
                println!(
                    "{:<10}  {:<8}  {:<8}  {:<10}  {:<16}  {}",
                    l.id,
                    fmt_interval_secs(l.interval_secs),
                    cap,
                    next,
                    claw_fleet_core::wiki::workspace_name_of(&l.workspace_path),
                    prompt
                );
            }
        }
        LoopCommands::Get { id, json } => match agent_loop::get(&id) {
            Some(rec) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&rec).unwrap_or_default());
                } else {
                    let now = now_ms_wall();
                    println!("id:        {}", rec.id);
                    if let Some(t) = &rec.title {
                        println!("title:     {t}");
                    }
                    println!("every:     {}", fmt_interval_secs(rec.interval_secs));
                    println!(
                        "next:      {}",
                        if rec.is_due(now) { "due".to_string() } else { fmt_duration_ms(rec.due_in_ms(now)) }
                    );
                    println!(
                        "done:      {}{}",
                        rec.iterations_done,
                        rec.max_iterations.map(|m| format!("/{m}")).unwrap_or_default()
                    );
                    println!("workspace: {}", rec.workspace_path);
                    println!("model:     {}", rec.model.as_deref().unwrap_or("<CLI 默认>"));
                    if let Some(s) = &rec.last_session_id {
                        println!("last:      {s}");
                    }
                    println!("prompt:    {}", rec.prompt);
                }
            }
            None => {
                eprintln!("no loop with id {id}");
                std::process::exit(1);
            }
        },
        LoopCommands::Update {
            id,
            interval,
            prompt,
            title,
            max,
            model,
            effort,
        } => {
            let interval_secs = match interval.as_deref() {
                Some(i) => match agent_loop::parse_interval(i) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            match agent_loop::update(
                &id,
                interval_secs,
                prompt.as_deref(),
                title.as_deref(),
                max,
                model.as_deref(),
                effort.as_deref(),
            ) {
                Ok(rec) => {
                    // Re-arm so the new schedule/generation takes effect; the old
                    // timer exits as superseded on its next wake.
                    let _ = agent_loop::arm_timer(&rec);
                    println!(
                        "ok: loop {} updated — every {}, next in {}, model={}, effort={}. 计时器已重挂。",
                        rec.id,
                        fmt_interval_secs(rec.interval_secs),
                        fmt_duration_ms(rec.due_in_ms(now_ms_wall())),
                        rec.model.as_deref().unwrap_or("<CLI 默认>"),
                        rec.effort.as_deref().unwrap_or("<默认>"),
                    );
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        LoopCommands::Stop { id } => {
            if agent_loop::stop(&id) {
                println!("ok: loop {id} stopped (its timer exits on next wake)");
            } else {
                eprintln!("no loop with id {id}");
                std::process::exit(1);
            }
        }
        LoopCommands::Run { id } => match agent_loop::run_now(&id) {
            Ok(sid) => match sid {
                Some(s) => println!("ok: loop {id} run now -> session {s} (schedule unchanged; next auto-fire is unaffected)"),
                None => println!("ok: loop {id} run now (schedule unchanged; next auto-fire is unaffected)"),
            },
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        LoopCommands::Create {
            interval,
            workspace,
            prompt,
            title,
            max,
            model: model_flag,
            effort: effort_flag,
            until,
        } => {
            let interval_secs = match agent_loop::parse_interval(&interval) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(2);
                }
            };
            let prompt = prompt.trim();
            if prompt.is_empty() {
                eprintln!("Error: --prompt is required.");
                std::process::exit(2);
            }
            // Inherit the creating session's workspace / model / effort / source,
            // exactly like handoff — so a loop created from a fable-5 session keeps
            // running on fable-5, in the session's real cwd (not a worktree that
            // may later be removed). `FLEET_AGENT_SOURCE` absent → None, which
            // `fire_once` resolves to the claude source, so a loop created from a
            // codex session wakes up as codex.
            let sid = resolve_session_id(session);
            let ctx = inherit_context_maybe_scanning(sid.as_deref(), session.is_some());
            // …except the workspace, which an explicit --workspace re-points at
            // another project.
            let workspace_path = match crate::commands::session::resolve_workspace_flag(
                workspace.as_deref(),
                &ctx,
            ) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(2);
                }
            };
            let until = until.as_deref().filter(|c| !c.trim().is_empty());
            // An explicit --model/--effort overrides the inherited value, and a
            // model naming another harness re-points every iteration at that
            // harness (see `agent_source::route_launch`).
            let route = match claw_fleet_core::agent_source::route_launch(
                &ctx,
                model_flag.as_deref(),
                effort_flag.as_deref(),
            ) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(2);
                }
            };

            match agent_loop::create(
                &workspace_path,
                prompt,
                title.as_deref(),
                interval_secs,
                max,
                route.model.as_deref(),
                route.effort.as_deref(),
                Some(route.agent_source.as_str()),
                sid.as_deref(),
                until,
            ) {
                Ok(rec) => {
                    let gate = match &rec.until_cmd {
                        Some(c) => format!(" gate=`{c}`(未满足则跳过本次迭代)。"),
                        None => String::new(),
                    };
                    // Arm the detached timer so the loop actually fires. A create
                    // that can't arm still leaves the record, and the Stop-hook
                    // reconcile will pick it up — so warn, don't fail.
                    match agent_loop::arm_timer(&rec) {
                        Ok(pid) => println!(
                            "ok: loop {} created — every {}, next in {}, in {}, model={}{}.{} \
                             计时器已启动 (pid {})。停止用 `fleet loop stop {}`。",
                            rec.id,
                            fmt_interval_secs(rec.interval_secs),
                            fmt_interval_secs(rec.interval_secs),
                            claw_fleet_core::wiki::workspace_name_of(&rec.workspace_path),
                            rec.model.as_deref().unwrap_or("<CLI 默认>"),
                            route.switch_note(),
                            gate,
                            pid,
                            rec.id,
                        ),
                        Err(e) => println!(
                            "ok: loop {} created (every {}), 但计时器启动失败: {e}。\
                             Fleet 桌面端或 `fleet serve` 在运行时会在 30 秒内自动补上。停止用 `fleet loop stop {}`。",
                            rec.id,
                            fmt_interval_secs(rec.interval_secs),
                            rec.id,
                        ),
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
}

fn now_ms_wall() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// `300` → `5m`, `7200` → `2h`, mirroring the accepted interval spellings.
fn fmt_interval_secs(secs: u64) -> String {
    if secs % 86400 == 0 {
        format!("{}d", secs / 86400)
    } else if secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Human "time until" for the NEXT column, coarse on purpose.
fn fmt_duration_ms(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}
