//! mDNS 环境诊断：同一 daemon 注册 + 浏览，打印全部事件（跑 15 秒）

use std::time::{Duration, Instant};

fn main() -> anyhow::Result<()> {
    let mdns = mdns_sd::ServiceDaemon::new()?;
    println!("[1] daemon 启动 OK");

    let si = mdns_sd::ServiceInfo::new(
        "_p2p-remote._tcp.local.",
        "test-device",
        "test.local.",
        "",
        47474,
        None::<std::collections::HashMap<String, String>>,
    )?;
    mdns.register(si)?;
    println!("[2] 服务已注册（test-device）");
    std::thread::sleep(Duration::from_millis(800));

    let rx = mdns.browse("_p2p-remote._tcp.local.")?;
    println!("[3] 浏览已启动，观察 15 秒…");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut found = false;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(ev) => match ev {
                mdns_sd::ServiceEvent::SearchStarted(t) => {
                    println!("[事件] SearchStarted: {t}");
                }
                mdns_sd::ServiceEvent::ServiceFound(t, name) => {
                    println!("[事件] ServiceFound: {name} ({t})");
                }
                mdns_sd::ServiceEvent::ServiceResolved(info) => {
                    found = true;
                    println!(
                        "[事件] ServiceResolved: instance={:?} port={} addresses={:?} txt={:?}",
                        info.fullname, info.port, info.addresses, info.txt_properties
                    );
                }
                other => println!("[事件] {other:?}"),
            },
            Err(e) => {
                println!("[recv 错误] {e}");
                break;
            }
        }
    }
    println!(
        "[结论] {}",
        if found {
            "同 daemon mDNS 互通正常 ✓"
        } else {
            "15 秒内未解析到任何服务 ✗（环境问题：防火墙 profile / 组播回环被禁用）"
        }
    );
    let _ = mdns.stop_browse("_p2p-remote._tcp.local.");
    let _ = mdns.unregister("test-device._p2p-remote._tcp.local.");
    Ok(())
}
