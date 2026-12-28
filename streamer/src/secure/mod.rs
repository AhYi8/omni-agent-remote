//! 锁屏 SYSTEM 模式：与普通用户态 streamer 复用同一个可执行文件，
//! 仅通过 `--broker`/`--worker` 子模式进入受保护的锁屏链路。

pub mod broker;
pub mod capture;
pub mod protocol;
pub mod win;
pub mod worker;

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn finish(mode: &str, result: anyhow::Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("streamer secure {mode} fatal: {e:#}");
            1
        }
    }
}

/// 处理 SYSTEM 锁屏子模式；普通推流命令行返回 None。
pub fn run_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--broker") {
        return Some(finish("broker", broker::run()));
    }
    if args.iter().any(|a| a == "--worker") {
        let session = arg_value(&args, "--session")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        let sid = arg_value(&args, "--sid").unwrap_or_default();
        let parent = arg_value(&args, "--parent")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        return Some(finish("worker", worker::run(session, &sid, parent)));
    }
    if args.iter().any(|a| a == "--dump-state") {
        return Some(finish("dump-state", worker::dump_state()));
    }
    None
}
