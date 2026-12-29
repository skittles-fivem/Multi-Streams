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
- Takes over the downloads you click in Chrome, with its extension.

**Uploads over FTP**

- Files and whole folders, to a PS5 (ftpsrv or etaHEN) or any other plain FTP server.
- Carries on after a dropped connection or a restart, and sends only what is missing.
- Looks at the end of the file on the server afterwards, or reads all of it back if you ask for that.
- Never replaces a file on the server without asking.

## Chrome

With the extension, a download you click in Chrome starts in Multi Streams by itself, in your usual
folder. No form opens and no window comes forward.

1. In Multi Streams, open **Settings**, **Browser** and click **Get the extension**. Its folder opens
   in Explorer.
2. In Chrome, open `chrome://extensions` and switch on **Developer mode**, at the top right.
3. Click **Load unpacked** and choose that folder.

Keep the folder, as Chrome loads the extension from it at every start. If you have another extension
that sends downloads to a program, switch it off.

- Multi Streams has to be running. Once the extension has connected, closing the window leaves it in
  the tray. While it isn't running, or can't use a link, Chrome downloads the file itself. So does it
  if the site gives Multi Streams another file than Chrome, or a page to sign in on.
- Chrome's own check of a file (Safe Browsing) isn't done for downloads that Multi Streams takes.
  Windows still knows that they are from the internet. Files ending in .dll stay in Chrome, which asks
  you before it keeps one.
- The site's sign-in goes along, so files that need one work too.
- If a download can't start, because the drive is full for one, the New download form opens and says
  why. To see that form every time, switch off **Start downloads from the browser right away**.
- The extension's button turns it off, or off for one site. In its options you can leave small files
  to Chrome.
- Files a page makes itself, the answers to forms, and what other extensions download stay in Chrome.
- After an update of Multi Streams, restart Chrome to get the new extension.

The extension talks to Multi Streams on this PC only, at 127.0.0.1, port 19388, 19389 or 19390. It
can't tell Multi Streams from another program that listens there while Multi Streams is closed and
pretends to be it. Such a program would get the links and sign-ins of your downloads.

## Not there yet

- FTP downloads, FTPS and SFTP.
- Uploading one file in several streams: the console's FTP servers can't take a file in pieces.
- It hasn't been tried on a real PS5. Uploads were tested against stand-ins for ftpsrv 0.23 and
  etaHEN 2.5B.
- The extension has only been tried in Chrome, not in other browsers.
- Combining two internet connections has only been tested on one PC, not with two real lines.
- The program isn't code-signed, so SmartScreen may warn about it.

Plain FTP isn't encrypted. Use it on your own network only.

## Building

Needs Windows, a current stable Rust toolchain and the Visual Studio C++ build tools.

```powershell
cargo build --release -p multi-streams-app
```

The program is then `target\release\multi-streams.exe`. Its settings and unfinished work are in
`%APPDATA%\Multi Streams`. Use `--data-folder=<full path>` to keep a trial run apart. Chrome doesn't
reach a trial, unless you also give it a port with `--browser-port=<number>`.

```powershell
cargo test --workspace --no-fail-fast
```

One of the tests clicks downloads in a real Chrome, unseen and with a profile of its own. It needs
Chrome and Python 3.12, and is skipped without them. `python extension/tests/run.py` tries the
extension by itself.

## Uploading to a PS5

1. Start the FTP server on the console and keep it awake.
2. Click **Upload**, add files or folders, and type the console's address.
3. Set the port: 2121 for ftpsrv, 1337 for etaHEN. Click **Connect**.
4. Choose a folder, such as `/data`, and click **Upload**.

If it says that the file should be checked again, restart the FTP server on the console first. ftpsrv
can keep an old connection open, and that connection can still cut the file.

## License

MIT, see [LICENSE](LICENSE). Parts of this are based on work by Anmol Kapil.
