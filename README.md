# pc-agent

A small Rust agent that gives me full, scriptable control of my own test
Windows PC — shell, files, processes, system info — over a token-authenticated
HTTP API, reachable only inside my Tailscale network.

Built because GUI automation with an approval card on every click is the wrong
tool for system work. One standing, revocable grant (tailnet membership + a
bearer token) replaces hundreds of per-action approvals.

## Architecture

```
  client (my automation / AI assistant)
        |
        |  HTTPS, bearer token, inside the tailnet only
        v
  Tailscale Serve  (https://<pc>.tailXXXX.ts.net, publicly trusted cert)
        |
        |  plain HTTP on loopback
        v
  pc-agent.exe  127.0.0.1:8765   (scheduled task, highest privileges)
        |
        +-- POST /exec          PowerShell / cmd, timeouts, capped output
        +-- /fs/*               list, read, write, mkdir, delete, move
        +-- /processes, /process/kill
        +-- GET /health, /system
        +-- agent-audit.log     every call, append-only
        +-- STOP file           kill switch: agent refuses all work
```

A second, independent layer is included for redundancy: key-only OpenSSH
Server reachable only from Tailscale addresses (`scripts/setup-ssh.ps1`).
Either layer alone gives full system access; together they cover each
other's failure modes.

## Security model

- **Network**: the agent binds `127.0.0.1` only. The only way in is
  Tailscale Serve, so the port is never on the public internet and there is
  no router port-forwarding. Tailscale ACLs can restrict which tailnet
  devices may reach this PC.
- **Auth**: every endpoint requires `Authorization: Bearer <token>`, compared
  in constant time. The token is 32 random bytes generated at install time,
  stored in `C:\ProgramData\PcAgent\token.txt` with an ACL for admins,
  SYSTEM and my user only. It is never logged, committed, or pasted in chat.
- **Privilege**: `/exec` is deliberately full shell access for the token
  holder, at the privilege level the agent runs with (scheduled task,
  highest privileges). Treat the token like a house key. This belongs on a
  test PC that is not signed in to personal mail, banking or primary
  accounts.
- **Audit**: every request and every executed command is appended to
  `agent-audit.log` with a timestamp.
- **Kill switch**: create `C:\ProgramData\PcAgent\STOP`, stop the `PcAgent`
  scheduled task, run `scripts/uninstall.ps1`, or remove the client device
  from the tailnet. Any one of these ends access immediately.
- **Supply chain**: zero external crates. The binary is std-only Rust, so
  there is nothing to audit beyond this repo and the toolchain.

## Install (Windows)

1. Install Tailscale on the PC, sign in, confirm it appears in the tailnet.
2. Get `pc-agent.exe`: download the `pc-agent-windows-x64` artifact from
   this repo's GitHub Actions, or build locally with `cargo build --release`.
3. Put `pc-agent.exe` next to `scripts/install.ps1` (or in the repo root).
4. In an **admin** PowerShell:

   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\install.ps1
   ```

5. The script installs to `C:\ProgramData\PcAgent`, generates the token,
   registers the logon task, runs `tailscale serve --bg 8765`, prints the
   tailnet HTTPS URL, and health-checks the agent.
6. Optional second layer, also admin PowerShell:

   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\setup-ssh.ps1
   ```

## API

All endpoints require the bearer token. Bodies and responses are JSON.

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/health` | — | `ok`, `version`, `hostname` |
| GET | `/system` | — | hostname, user, OS, arch, pid, uptime, cwd, exe, home |
| POST | `/exec` | `command`, optional `shell` (`powershell`/`cmd`/`bash`/`sh`), `cwd`, `timeout_secs` (default 120, max 3600) | `exit_code`, `stdout`, `stderr`, `timed_out`, `duration_ms` |
| GET | `/fs/list?path=` | — | entries with name, path, is_dir, size |
| GET | `/fs/read?path=` | — | content (1 MiB cap), size, truncated flag |
| POST | `/fs/write` | `path`, `content`, optional `append` | path, bytes written |
| POST | `/fs/mkdir` | `path` | path, created |
| POST | `/fs/delete` | `path`, optional `recursive` | path, deleted |
| POST | `/fs/move` | `from`, `to` | from, to |
| GET | `/processes` | — | process list output |
| POST | `/process/kill` | `pid` | pid, exit_code, stdout, stderr |

Examples:

```bash
BASE=https://<pc>.tailXXXX.ts.net
AUTH="Authorization: Bearer $AGENT_TOKEN"

curl -s -H "$AUTH" $BASE/health
curl -s -H "$AUTH" $BASE/system
curl -s -H "$AUTH" -X POST $BASE/exec \
  -d '{"command":"Get-Service | Where-Object Status -eq Running | Select-Object -First 5 Name"}'
curl -s -H "$AUTH" "$BASE/fs/list?path=C%3A%5CUsers"
curl -s -H "$AUTH" -X POST $BASE/fs/write \
  -d '{"path":"C:\\Temp\\note.txt","content":"hello"}'
```

Output is capped at 200 KB per stream; request bodies at 10 MB; file reads
at 1 MiB. Commands that exceed `timeout_secs` are killed and reported with
`timed_out: true`.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `AGENT_TOKEN` | — | bearer token (or use the file below) |
| `AGENT_TOKEN_FILE` | — | file containing the bearer token |
| `AGENT_BIND` | `127.0.0.1:8765` | listen address; keep on loopback |
| `AGENT_AUDIT_LOG` | next to binary | audit log path |
| `AGENT_STOP_FILE` | `STOP` next to binary | kill-switch file path |

The agent refuses to start without a token of at least 16 characters, and
warns loudly if bound beyond loopback.

## Development

```bash
cargo test            # unit tests: JSON, auth compare, exec, timeout kill
cargo build --release # target/release/pc-agent(.exe)
```

The agent also runs on Linux (bash shell, `ps`, `kill`), which is how it is
tested locally before Windows deployment. A GitHub Actions workflow that
builds and tests on `windows-latest` and uploads `pc-agent.exe` as an
artifact is included at `docs/ci/build-windows.yml`; move it to
`.github/workflows/build-windows.yml` to enable it (creating workflow files
needs a GitHub permission the automation app used for the initial upload
does not hold).

## Honest limitations

- The PC must be powered on, awake and signed in (the task runs at logon).
- This is system access, not GUI access: it cannot click through UAC
  prompts, the Windows sign-in screen, or interact with the desktop session
  visually. GUI work still needs a computer-control tool.
- Admin power depends on the task's privilege level. "Highest privileges"
  covers most system work; kernel-level and some protected-process actions
  remain out of reach, as they should.
- A leaked token is full machine access at agent privilege. Rotate by
  deleting `token.txt` and re-running the installer; revoke by removing
  tailnet access.

## Roadmap

- MCP wrapper exposing these endpoints as typed tools for AI clients.
- Screenshot + input injection endpoints for the GUI gap.
- Signed releases instead of CI artifacts.

## License

Copyright 2026 Omkar Talathi.

Licensed under the Apache License, Version 2.0. You may use, modify and
distribute this software, including commercially, provided you keep the
copyright and attribution notices intact, mark any changes you make, and
include the license text. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

## Eyes (test branch)

Text-first GUI observation so an AI assistant does not burn vision tokens on
screenshots every step:

- `GET /windows` — visible windows with title, class, pid, rect, foreground.
- `GET /ui-tree?hwnd=` — compact child-control tree (`@eN` refs, role, name, rect).
- `GET /observe` — tries the text tree first; only if it is too sparse to
  verify does it fall back to a downscaled JPEG screenshot, with
  `fallback_reason`, scale and origin metadata.
- `GET /screenshot?max_width=1024` — explicit screenshot fallback.
- `POST /click`, `POST /type`, `POST /key` — SendInput injection.

Phase 2: full UI Automation tree/invoke for custom-rendered apps, then a
Chrome DevTools proxy for web tasks. Screenshots stay the last resort.
