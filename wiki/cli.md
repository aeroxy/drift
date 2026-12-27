# CLI Commands

drift uses clap subcommands. Run `drift` with no subcommand to start the server.

## Starting the server

```bash
drift [--port <PORT>] [--target <HOST>] [--password <PW>]
      [--max-password-attempts <N>] [--password-cooldown <MINUTES>] [--trust-proxy]
      [--disable-ui] [--allow-insecure-tls] [--daemon]
```

Starts the web UI on the given port (default: random free port). If `--target` is provided, connects to the remote server for bidirectional file browsing and transfer.

| Flag | Description |
|------|-------------|
| `--port <PORT>` | Port to listen on (default: random) |
| `--target <HOST>` | Remote to connect to, e.g. `192.168.0.2:8000` or `wss://example.com` |
| `--password <PW>` | Password that other drifts need to connect and that the web UI asks for. Also sent to `--target`. Without it, drift is open to everyone who can reach the port |
| `--max-password-attempts <N>` | Wrong passwords a client may send before it has to wait (default: 3) |
| `--password-cooldown <MINUTES>` | How long it then has to wait (default: 30). `0` turns the limit off |
| `--trust-proxy` | Count wrong passwords by the client address that a reverse proxy on this machine puts last in `X-Forwarded-For`. Without it, all clients behind the proxy share one count |
| `--disable-ui` | Expose only `/ws` — disable the REST API and embedded frontend. Use when serving behind a public reverse proxy. |
| `--allow-insecure-tls` | Accept self-signed / invalid TLS certificates when connecting to a `wss://` target |
| `--daemon` | Start the server in the background. Logs are appended to `./drift.log` in the current directory. Prints PID on exit. |

### Background daemon

```bash
drift --port 8000 --daemon
# drift daemon started (PID: 12345)
# Logs: /path/to/cwd/drift.log

tail -f drift.log     # follow logs
kill 12345            # stop the daemon
```

### Reverse-proxy deployment (e.g. caddy with wss://)

Run drift with `--disable-ui` so only the encrypted `/ws` endpoint is reachable from the internet:

```bash
# Server side
drift --port 8000 --disable-ui --daemon

# Client side (connecting via wss://)
drift ls --target wss://aero.example.com/drift
drift pull --target wss://aero.example.com/drift somefile.txt
```

Caddy config (strips `/drift` prefix before proxying):
```caddy
aero.example.com {
    handle_path /drift/* {
        reverse_proxy localhost:8000
    }
}
```

To serve the web UI through the proxy as well, leave out `--disable-ui`, set `--password`, and give drift its own host name, because the page expects to live at `/`:

```caddy
drift.example.com {
    reverse_proxy localhost:8000
}
```

The proxy must forward the original `Host` header. Caddy does; nginx needs `proxy_set_header Host $http_host;`. Without a password the web UI is not served under a domain name (see [Web Access](protocol.md#web-access)).

### Wrong passwords behind a proxy

To drift, every client behind a proxy has the proxy's address, so one client that keeps sending wrong passwords makes all of them wait. If the proxy runs on the same machine as drift, add `--trust-proxy`, with or without `--disable-ui`, to count each client separately. It has no effect for a proxy on another machine or in another container.

Use it only if the proxy adds the client to `X-Forwarded-For`. Caddy does; nginx needs `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`. Don't use it for SSH or TCP tunnels: they add nothing, so clients could invent an address for every attempt.

## `send` — Send a file or folder

```bash
drift send --target <HOST> <PATH> [--password <PW>] [--allow-insecure-tls]
```

Connects to a running drift server, sends the file or folder, prints progress, and exits. Folders are automatically compressed to tar.gz before transfer.

## `ls` — List remote files

```bash
drift ls --target <HOST> [PATH] [--password <PW>] [--allow-insecure-tls]
```

Connects to a running drift server and lists files at the given path (or root if omitted). Output format is similar to `ls -lh`:

```
hostname:/path/to/dir
drwxr-xr-x  4.0K  2026-04-05 14:30  Documents/
-rw-r--r--  1.2M  2026-04-04 09:15  report.pdf
```

## `pull` — Pull a file or folder

```bash
drift pull --target <HOST> <REMOTE_PATH> [--output <DIR>] [--password <PW>] [--allow-insecure-tls]
```

Connects to a running drift server and downloads the specified file or folder. The remote path is relative to the server's root directory.

- `--output` / `-o`: local directory to write to (defaults to current directory)
- Folders are received as tar.gz and automatically extracted
- Progress is logged during transfer

### Pull flow

1. Client connects and performs encrypted handshake
2. Client sends `BrowseRequest` for the parent directory to discover file metadata
3. Client sends `TransferRequest` with `Direction::Pull`
4. Server accepts and streams file data as encrypted binary frames
5. Client writes chunks to disk via `ChunkedWriter`
6. On `TransferComplete`, client finalizes the write and sends `TransferFinalized`
7. For directories: the received tar.gz archive is extracted and cleaned up

## Reconnecting after a drop

When the server-to-server connection is interrupted (network blip, remote restart), the server keeps the most recent target/password in memory. The web UI shows a **Reconnect** button next to the standard "Connect to remote" link, and `POST /api/reconnect` re-establishes without prompting for credentials.

CLI-initiated targets (`drift --target host:8000`) seed the reconnect slot at startup, so a fresh browser tab can recover a CLI-launched session without ever having seen the credentials. An intentional disconnect (red Unplug button or `POST /api/disconnect`) clears the stored credentials.

## Target format

All commands accept `--target` in three forms:

| Form | Scheme |
|------|--------|
| `192.168.0.2:8000` | `ws://` (default) |
| `ws://192.168.0.2:8000` | explicit plain |
| `wss://example.com/drift` | TLS; `/ws` appended to path |

## Backward compatibility

The old flat-arg syntax still works:

```bash
drift --port 8000                              # start server
drift --target host:8000 --file path           # same as: drift send --target host:8000 path
```
