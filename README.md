# Multi Streams

A Windows download and upload manager written entirely in Rust, window included.

## Download

Get `multi-streams.exe` from the [Releases page](https://github.com/skittles-fivem/Multi-Streams/releases/latest).
Nothing gets installed.

## What it does

**Downloads from the web**

- Splits a file into 1 to 128 streams, which you can change while it runs.
- Uses several internet connections for one download, each stream tied to its own network adapter.
- Pauses, resumes and picks up where it was after a crash or restart.
- Queue, schedule, speed limits, and speed and data limits for each network.

**Uploads over FTP**

- Files and whole folders, to a PS5 (ftpsrv or etaHEN) or any other plain FTP server.
- Carries on after a dropped connection or a restart, and sends only what is missing.
- Looks at the end of the file on the server afterwards, or reads all of it back if you ask for that.
- Never replaces a file on the server without asking.

## Not there yet

- FTP downloads, FTPS and SFTP.
- Uploading one file in several streams: the console's FTP servers can't take a file in pieces.
- It hasn't been tried on a real PS5. Uploads were tested against stand-ins for ftpsrv 0.23 and
  etaHEN 2.5B.
- Combining two internet connections has only been tested on one PC, not with two real lines.
- The program isn't code-signed, so SmartScreen may warn about it.

Plain FTP isn't encrypted. Use it on your own network only.

## Building

Needs Windows, a current stable Rust toolchain and the Visual Studio C++ build tools.

```powershell
cargo build --release -p multi-streams-app
```

The program is then `target\release\multi-streams.exe`. Its settings and unfinished work are in
`%APPDATA%\Multi Streams`. Use `--data-folder=<full path>` to keep a trial run apart.

```powershell
cargo test --workspace --no-fail-fast
```

## Uploading to a PS5

1. Start the FTP server on the console and keep it awake.
2. Click **Upload**, add files or folders, and type the console's address.
3. Set the port: 2121 for ftpsrv, 1337 for etaHEN. Click **Connect**.
4. Choose a folder, such as `/data`, and click **Upload**.

If it says that the file should be checked again, restart the FTP server on the console first. ftpsrv
can keep an old connection open, and that connection can still cut the file.

## License

MIT, see [LICENSE](LICENSE). Parts of this are based on work by Anmol Kapil.
