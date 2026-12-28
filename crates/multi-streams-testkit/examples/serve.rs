//! A server to try the app with: `cargo run -p multi-streams-testkit --example serve -- <port> <MiB of each
//! file> <KiB a second for each connection, 0 for no limit>`. Then download
//! `http://127.0.0.1:<port>/1/one.bin`, `/2/two.bin` and so on. Every 2 seconds it says how many
//! connections each of those two has.
//!
//! `-- check <file> <number> <MiB>` tells whether a downloaded file is what was served.

use std::time::Duration;

use multi_streams_testkit::server::{Server, first_difference};

fn main() -> std::io::Result<()> {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let number = |at: usize, otherwise: u64| {
        let word = words.get(at).and_then(|word| word.parse().ok());
        word.unwrap_or(otherwise)
    };
    if words.first().is_some_and(|word| word == "check") {
        let file = std::path::Path::new(words.get(1).map_or("", String::as_str));
        match first_difference(file, number(2, 1), number(3, 64) << 20)? {
            None => println!("exactly what was served"),
            Some(at) => {
                println!("WRONG from byte {at}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    let port = u16::try_from(number(0, 8800)).unwrap_or(8800);
    let server = Server::start(port, number(1, 64) << 20)?;
    server.set_rate(number(2, 0) << 10);
    let links = [server.url(1, "one.bin"), server.url(2, "two.bin")];
    println!("{}\n{}", links[0], links[1]);
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let [one, two] = [0, 1].map(|at| (server.busy(&links[at]), server.sent(&links[at]) >> 20));
        println!(
            "one: {} connections, {} MiB sent; two: {} connections, {} MiB sent",
            one.0, one.1, two.0, two.1
        );
    }
}
