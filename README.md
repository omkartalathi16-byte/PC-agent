# pc-agent

Lets an AI assistant work on a Windows PC: run PowerShell, manage files, and
see and use any app, including browsers and Electron apps that are minimized or
behind other windows. A second small program, **pc-voice**, adds a shortcut key
and spoken commands.

Everything is Rust. The agent is one 1 MB exe with two dependencies.

```
 AI assistant ── HTTPS + token, inside the tailnet ──> Tailscale Serve
                                                            │
 pc-voice ── types your spoken commands ──┐                 │ 127.0.0.1:8765
 (Ctrl+Alt+M)     into the chat app       ▼                 ▼
                                    pc-agent.exe  (highest privileges)
                                      /exec        PowerShell, cmd
                                      /see /do     read and use apps
                                      /mcp         the same as MCP tools
                                      /fs/*        files
```

## Install

You need an admin PowerShell and, for access from outside this PC,
[Tailscale](https://tailscale.com) signed in.

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build.ps1     # or put the released files in dist\
powershell -ExecutionPolicy Bypass -File scripts\install.ps1
```

The installer copies the programs to `C:\ProgramData\PcAgent`, creates the
token, starts both programs at every logon and prints the tailnet address. Run
it again to update. Options: `-SkipVoice`, `-SkipTailscaleServe`, `-Port`.
Remove everything with `scripts\uninstall.ps1`.

`build.ps1` works with the GNU or the Microsoft Rust toolchain.

Step by step, and how to connect other AIs: [docs/AGENT_SETUP.md](docs/AGENT_SETUP.md).

## Tell the AI how to use it

Give the AI the text of [docs/AI_GUIDE.md](docs/AI_GUIDE.md). It is one page and
written for small, cheap models too. The agent also serves it at `GET /guide`.

| Call | What it does |
|---|---|
| `POST /exec` | Runs PowerShell (or `cmd`) and returns output, errors and exit code |
| `GET /see?window=chrome` | Lists what is in a window as text, with a ref for each control |
| `POST /do` | Runs several steps: open, click, type, key, scroll, wait, run |
| `POST /mcp` | The same as an MCP server (streamable HTTP) |
| `GET /fs/find?name=` | Finds files by name in seconds |
| `GET /screenshot?window=` | JPEG, for the rare case where text is not enough |

```bash
curl -H "Authorization: Bearer $TOKEN" $BASE/do -d '{"window":"Notepad","steps":[
  {"do":"open","app":"notepad"},
  {"do":"type","on":"text box","text":"Hello"},
  {"do":"key","keys":"ctrl+s"}]}'
```

What makes it work for weaker models:

- Controls are found by name, and a wrong name gets a list of the right ones.
- Every answer says what happened, what to do instead, and shows the new screen.
- If several windows match a name it asks which one, instead of guessing.
- Typing stops at once if another window takes the focus.
- Sending the same failing request again gets a warning instead of a loop.
- A slow or frozen app does not hold up the others. After a few seconds the
  window is read from its picture instead, and long Word documents are read page
  by page as they are on the screen.
- A screenshot that shows nothing new is not sent again over MCP. A click in a
  screenshot follows its window if that moved, and is refused if the window
  changed size or another one is there now.
- "Click this": with `mouse` as the window name, the answer starts with what is
  under the mouse pointer.
- Waiting ends as soon as the window has finished changing, so a wait that was
  guessed too long costs nothing.
- If you had unsent text in a chat box, it is put back after the AI has sent its
  message.
- Passwords are never shown.

### All endpoints

| Method | Path | Body or query |
|---|---|---|
| GET | `/guide`, `/health`, `/system` | |
| POST | `/exec` | `command`; optional `shell`, `cwd`, `timeout_secs` (120, max 3600), `session`, `max_output` |
| GET | `/windows` | |
| GET | `/see` | `window`, `find`, `ocr` |
| POST | `/do` | `steps`; optional `window`, `see`, `give_back_focus`, `front` (show the window once and leave it there) |
| GET | `/screenshot` | `window` or whole screen, `max_width` |
| GET | `/fs/find` | `name`; optional `folder` (your user folder), `max` (30) |
| GET | `/fs/list`, `/fs/read` | `path` |
| POST | `/fs/write` | `path`, `content`, optional `append` |
| POST | `/fs/mkdir`, `/fs/delete`, `/fs/move` | `path`; `path`, `recursive`; `from`, `to` |
| GET, POST | `/processes`, `/process/kill` | `pid` |
| | `/observe`, `/uia-tree`, `/ui-tree`, `/click`, `/type`, `/key` | From version 0.1, kept for old clients |

## With the Claude desktop app

No installation and no Tailscale needed. Quit the Claude app, then:

```powershell
scripts\connect-claude.ps1   # once: connects both directions
scripts\start.ps1            # starts the agent and the voice program
```

Open the Claude app again. Press the **Copilot key** (or Ctrl+Alt+M): Claude
shows for a moment, its own voice mode starts, and your window comes back. When
the sign says "Claude is listening", just talk, in any language Claude knows; no
name is needed first. Press the key again to stop.

A chat can only use this PC while Claude shows the PC's name and "Connected" next
to the message box. Old chats lose that. If the open chat is not connected, the
key starts a new one with a short first message (`chat_first` in `voice.json`).

The window Claude works in comes to the front once and stays there. While you
type or use the mouse yourself, it keeps working behind your windows instead.

Claude gets the tools `powershell`, `see`, `do`, `find_files` and `screenshot`.
Whether it asks before using them is set next to its message box ("Permission
mode"). `start.ps1` asks for admin rights when it starts, for full control.

In this mode your speech goes to Claude's servers and Claude hears everything
said near the microphone. The `wake`, `ask_first` and `text_box` settings below
are not used. To go back to speech recognition on this PC, set `voice_start` to
`""` in `voice.json`.

While `pc-voice` runs, the Copilot key no longer opens Copilot. To take it back,
remove `copilot` from `hotkey` in `voice.json`.

## Direct use, without Tailscale

A program on **this PC** needs no network setup at all. It calls the agent
directly and reads the token from its file:

```powershell
$H = @{ Authorization = "Bearer $(Get-Content C:\ProgramData\PcAgent\token.txt)" }
Invoke-RestMethod http://127.0.0.1:8765/see -Headers $H
Invoke-RestMethod http://127.0.0.1:8765/do -Method Post -Headers $H -Body '{"steps":[{"do":"open","app":"notepad"}]}'
```

An AI app that supports MCP servers gets the address `http://127.0.0.1:8765/mcp`
and the same `Authorization` header.

This works for apps that make the call from this PC. An AI that runs in the
cloud cannot reach `127.0.0.1`; for that you need Tailscale or another HTTPS
tunnel.

## Working in the background

- **Reading and clicking** do not take the focus from the window you are using.
- **Minimized windows** are opened behind your other windows, because browsers
  and Electron apps stop updating their text while minimized. A fully covered
  browser window may flash for a moment for the same reason.
- **Long text** (200 characters or more) and messages with several lines in chat
  boxes are pasted. Your clipboard is put back afterwards and the text stays out
  of the clipboard history. `"keyboard":true` types it instead.
- **Chat and mail boxes, shortcuts and scrolling some apps** need the real
  keyboard or mouse. Those bring the window to the front for about a second;
  `"give_back_focus":true` then returns you to your window.
- **Apps running as admin** can only be controlled if the agent runs as admin
  too. `start.ps1` and the installer set that up. The agent then still opens
  apps with your normal rights, except those that need admin rights themselves
  (Task Manager, installers) and steps with `"admin":true`.
- **UAC prompts and the lock screen** cannot be controlled. The agent says so
  instead of failing silently.

## Voice

Press **Ctrl+Alt+M**. The chat app opens in the background and the microphone
turns on. Press it again, or say "Muse, stop listening", to turn it off.

While it runs, a sun is at the top of the screen: dark orange with a turning arc
means it is starting, and **bright with a red light and a red glow means the
microphone is on**. When there is something to say, it unrolls into a strip with
the text and rolls up again. When you turn the microphone off, the sun goes away.
If the app was using its own voice (`voice_start`), its window closes too, unless
you were already in it when you turned the voice on; the app itself goes on
running next to the clock. The same happens when the app ends its voice by itself.

Drag the sun with the mouse to where you want it. Clicks elsewhere on the strip,
and everything an AI clicks, go through it. Right-click the sun next to the clock
to choose another symbol, to put it back at the top,
or to show it all the time.

- "**Muse**, open the calculator" is typed into the chat and sent.
- Anything that does not start with the name is ignored and not stored.
- Words like *delete*, *send* or *buy* are repeated on the strip, and sent only
  after you say "yes".

Speech is turned into text on this PC with OpenAI's Whisper (tiny.en, English).
No audio leaves the PC. Commands meant for the assistant are written to
`voice.log`.

Settings are in `C:\ProgramData\PcAgent\voice.json`; restart pc-voice after
changing them (tray icon, Quit, then start the `PcVoice` task).

| Setting | Meaning |
|---|---|
| `hotkey` | For example `ctrl+alt+m`, `f9`, `win+shift+space` |
| `app`, `app_args` | What to open: a Start menu name, or an exe and its arguments |
| `window` | Part of the title of the chat window |
| `text_box` | Name of the box to type in; `text box` finds the main one |
| `wake` | Names it listens to. `[]` sends **everything** it hears |
| `mode` | A control to pick first in apps with several modes, such as `radio Claude` |
| `voice_start` | The app's own voice button, such as `button Use voice mode`. The shortcut then uses that instead of recognizing speech here |
| `voice_stop` | The buttons that end it, such as `["button Stop", "button Cancel"]` |
| `chat_ready` | What the app shows when the open chat can use this PC, such as `button MY-PC, Connected`. Empty: do not check |
| `chat_new`, `chat_first` | The control that starts a new chat, and the first message to type there, for when `chat_ready` is missing |
| `ask_first` | Words that need a spoken "yes". `[]` never asks |
| `look` | The symbol: `sun`, `moon`, `crescent` or `planet` |
| `circle_when_off` | `true` shows the symbol while the microphone is off, too |
| `close_window` | `false` leaves the app's window open when its voice is turned off |
| `place` | Where you dragged it, in pixels. `[]` is the top of the screen |
| `answer_stop` | The app's button that ends an answer, such as `button Stop response`. Esc twice presses it |

To use a chat site instead of an app, set `app` to your browser's exe,
`app_args` to `--app=https://the-site` and `window` to a word in its title.

To test the microphone without the chat app, run this and speak for 30 seconds:

```powershell
& "C:\ProgramData\PcAgent\pc-voice.exe" --test-mic | Out-Host
```

It shows every sentence it understood and what it would do with it. Nothing is
sent or kept. `--check-mic` only shows how loud the microphone is.

## Security

This gives whoever holds the token **full control of the PC, with admin rights**.
Use it on a test PC without personal mail, banking or main accounts.

- **Network**: the agent listens on `127.0.0.1` only. Tailscale Serve is the only
  way in from outside; limit it further with Tailscale ACLs.
- **Token**: 32 random bytes in `C:\ProgramData\PcAgent\token.txt`, readable by
  admins, SYSTEM and you. Any program running under your account can therefore
  read it. To replace it, delete the file and run the installer again.
- **Log**: every request goes to `agent-audit.log`. Typed text is left out.
- **Emergency stop**: press **Esc twice** quickly. You hear a sound, the AI stops
  in the middle of what it is doing, and nothing new starts for 10 seconds. The
  AI is told that you stopped it. pc-voice turns the microphone off as well. This only applies while an AI is working, or
  up to a minute after; otherwise Esc is just Esc. If a window that runs as
  admin is in front, the agent only notices it when it runs as admin too.
- **Kill switch**: create `C:\ProgramData\PcAgent\STOP`, or stop the `PcAgent` task.

Versions before 0.2 did not manage to protect the token file: the permission
command failed without a message, so other accounts on the PC could read it. If
you installed one, delete `token.txt` and run the installer again.

`scripts\setup-ssh.ps1` is a separate, optional way in over SSH. It gives admin
access to the key written in the script. **Put your own public key there first.**

## Finding problems

Create an empty file `C:\ProgramData\PcAgent\DEBUG` (or install with
`-DebugLog`), repeat what went wrong, and look at:

- `agent-debug.log`: every request, every step with its time and the window in
  front, and every answer
- `voice.log`: every sentence it heard, how loud it was, and what it did with it

Delete `DEBUG` when you are done. While it exists, the logs contain what was on
the screen and **everything said near the microphone while it is on**. Typed text
is left out, but the screen shown afterwards may contain it. Crashes are always
recorded in `agent-debug.log`.

## Speed

Measured on a Windows 11 laptop, December 2026:

| | |
|---|---|
| PowerShell command | 15–25 ms (version 0.1: 450 ms) |
| PowerShell command in a session | 5–7 ms |
| Read a web page | 45–65 ms |
| Read VS Code | 75–135 ms; 0.5 s with a very long page open |
| Read a fully covered browser window | 245 ms |
| Spoken command to text | 0.4–1.6 s after you stop talking |
| Memory | agent 48 MB plus 2 waiting PowerShells; voice 190 MB listening, 38 MB off |

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `AGENT_TOKEN`, `AGENT_TOKEN_FILE` | `token.txt` in `--dir` | The token, or the file with it |
| `AGENT_BIND` | `127.0.0.1:8765` | Listen address; keep it on loopback |
| `AGENT_AUDIT_LOG`, `AGENT_STOP_FILE` | in `--dir` | Log and kill switch |
| `AGENT_PS_POOL` | `2` | PowerShells kept ready |

See `pc-agent --help` and `pc-voice --help`.

## Development

```powershell
cargo test --workspace     # with the GNU toolchain: cargo +stable-x86_64-pc-windows-gnu test ...
```

With the GNU toolchain, pc-voice needs a build path without spaces;
`scripts\build.ps1` takes care of that. The agent also compiles without the
Windows parts, for work on the HTTP and shell code.

## License

Copyright 2026 Omkar Talathi. Apache License 2.0; see [LICENSE](LICENSE) and
[NOTICE](NOTICE).
