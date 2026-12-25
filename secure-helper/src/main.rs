//! OAR 锁屏助手入口。普通权限 streamer 不直接触碰 Winlogon；
//! 只有本程序以 SYSTEM 运行在目标交互会话时才访问安全桌面。

mod broker;
mod capture;
mod protocol;
mod win;
mod worker;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version") {
        println!("secure-helper {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let result = if args.iter().any(|a| a == "--broker") {
        broker::run()
    } else if args.iter().any(|a| a == "--worker") {
        let session = arg_value(&args, "--session")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        let sid = arg_value(&args, "--sid").unwrap_or_default();
        let parent = arg_value(&args, "--parent")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        worker::run(session, &sid, parent)
    } else if args.iter().any(|a| a == "--dump-state") {
        worker::dump_state()
    } else {
        eprintln!("usage: secure-helper --broker | --worker --session N --sid SID | --version");
        std::process::exit(2);
    };
    if let Err(e) = result {
        eprintln!("secure-helper fatal: {e:#}");
        std::process::exit(1);
    }
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}
