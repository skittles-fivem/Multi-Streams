//! Runs the test server by hand. Listens on 127.0.0.1 only.

use multi_streams_testkit::ftp::*;
use std::time::Duration;

const HELP: &str = "\
cargo run -p multi-streams-testkit --example ftp -- ftpsrv|etahen FOLDER [options]

  --port N            default: 2121 for ftpsrv, 1337 for etahen
  --throttle N        bytes per second
  --disk-full-at N    no file can grow past N bytes
  --deny PATH         writing below this FTP path is refused
  --no-rest           REST is not supported
  --pasv A.B.C.D      put a wrong address in PASV replies
  --max N             refuse more than N connections
  --refuse-login      answer every login with 530
  --fault SPEC        [*]TRIGGER=ACTION; * means every time. May be given more than once.
                      Triggers: up:N down:N cmd:NAME greeting aborted size
                      Actions:  drop-data drop-control drop stall stall:SECONDS mute
                                restart:MILLISECONDS reply:TEXT lose:N zero:N
                                size:N size-offset:N

Stop it with Ctrl+C.";

fn options() -> Result<(Config, Vec<Fault>), String> {
    let mut args = std::env::args().skip(1);
    let (flavor, port) = match args.next().as_deref() {
        Some("ftpsrv") => (Flavor::FtpSrv023, 2121),
        Some("etahen") => (Flavor::EtaHen25b, 1337),
        _ => return Err(HELP.into()),
    };
    let mut c = Config::new(flavor, args.next().ok_or(HELP)?);
    c.port = port;
    let mut faults = Vec::new();
    while let Some(name) = args.next() {
        let mut value = || args.next().ok_or(format!("{name} needs a value"));
        fn num<T: std::str::FromStr>(v: String) -> Result<T, String> {
            v.parse()
                .map_err(|_| format!("\"{v}\" is not a usable number"))
        }
        match name.as_str() {
            "--port" => c.port = num(value()?)?,
            "--throttle" => c.throttle = Some(num(value()?)?),
            "--disk-full-at" => c.disk_full_at = Some(num(value()?)?),
            "--deny" => c.denied.push(value()?),
            "--no-rest" => c.rest = RestMode::Refused,
            "--pasv" => {
                let ip: std::net::Ipv4Addr = value()?
                    .parse()
                    .map_err(|_| "--pasv needs an IPv4 address")?;
                c.pasv_address = Some(ip.octets());
            }
            "--max" => c.max_connections = Some(num(value()?)?),
            "--refuse-login" => c.login = Login::Refuse,
            "--fault" => faults.push(value()?.parse()?),
            _ => return Err(format!("unknown option {name}\n\n{HELP}")),
        }
    }
    Ok((c, faults))
}

fn main() {
    let run = || -> Result<(), String> {
        let (config, faults) = options()?;
        let flavor = config.flavor;
        let server = start(config).map_err(|e| format!("cannot start: {e}"))?;
        faults.into_iter().for_each(|f| server.add_fault(f));
        println!(
            "{flavor:?} on 127.0.0.1:{}, folder {}",
            server.port(),
            server.root().display()
        );
        let mut shown = 0;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let c = server.counters();
            for line in &c.commands[shown..] {
                println!("{line}");
            }
            shown = c.commands.len();
        }
    };
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(2);
    }
}
