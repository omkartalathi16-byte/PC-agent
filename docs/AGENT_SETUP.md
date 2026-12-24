# PC agent: how it works and how to connect an AI to it

This guide is for someone who has never seen this project. It explains what the
parts do, how the current setup with the Claude desktop app works, and how to
connect a different AI.

It describes version 0.2.0, checked against the source code on 24 December 2026.

**Placeholders.** Replace these with your own values:

| Placeholder | Meaning |
|---|---|
| `C:\path\to\pc-agent` | The folder of this project |
| `<TOKEN>` | The secret text in `token.txt`. Never put the real one in a document, a chat or a screenshot |
| `<YOUR-PC-NAME>` | The name of your PC (type `hostname` in PowerShell to see it) |

**Contents**

1. [Overview](#1-overview)
2. [The current setup with Claude](#2-the-current-setup-with-claude)
3. [Tools and HTTP calls](#3-tools-and-http-calls)
4. [Connecting other AI agents](#4-connecting-other-ai-agents)
5. [What is specific to Claude in the code](#5-what-is-specific-to-claude-in-the-code)
6. [Security](#6-security)
7. [Troubleshooting](#7-troubleshooting)

---

## 1. Overview

### What it is

PC agent is a small Windows program that lets an AI work on your PC. The AI can:

- run PowerShell commands,
- read what is in a window, as text,
- click, type and press keys in any app,
- take a screenshot when text is not enough.

PC agent is **not** an AI. It does not think or decide anything. It waits for
requests, carries them out and sends back the result. The AI is a separate
program, such as the Claude desktop app.

### The main parts

| Part | What it does | Where the code is |
|---|---|---|
| **The agent**: `pc-agent.exe serve` | Runs in the background with admin rights and does the real work. Listens on `127.0.0.1:8765` | `src/main.rs` and the rest of `src/` |
| **The bridge**: `pc-agent.exe mcp` | The same exe in a second role. An AI app starts it. It passes the app's requests on to the agent | `src/bridge.rs` |
| **The voice program**: `pc-voice.exe` | Watches the Copilot key, turns the AI app's voice on and off, shows the sun symbol. Optional | `voice/src/` |
| **The AI guide** | One page of instructions for the AI. It is built into the exe | `docs/AI_GUIDE.md` |
| **The scripts** | Build, start, connect, install | `scripts/` |

Two words you will see often:

- **MCP** (Model Context Protocol) is a common standard for giving tools to an
  AI app. Many AI apps support it.
- **Token** is a long secret text. Every request must contain it. Without it the
  agent refuses to do anything.

### How a request travels

```
  YOU: "Open Notepad and write hello"
   |
   v
+---------------------------+         +------------------------+
|  AI app                   | <-----> |  The AI model          |
|  (Claude desktop app)     | internet|  (runs in the cloud)   |
+---------------------------+         +------------------------+
   |  ^
   |  |  JSON messages through stdin / stdout
   v  |
+---------------------------+
|  Bridge                   |   normal rights
|  pc-agent.exe mcp         |   reads token.txt, adds the token
+---------------------------+
   |  ^
   |  |  HTTP: POST http://127.0.0.1:8765/mcp
   v  |  Authorization: Bearer <TOKEN>
+---------------------------+
|  Agent                    |   ADMIN rights
|  pc-agent.exe serve       |   checks the STOP file, the token
|                           |   and "Esc twice", writes the log
+---------------------------+
   |  ^
   v  |
+---------------------------+
|  Windows                  |   PowerShell, windows, mouse,
|                           |   keyboard, screen, files
+---------------------------+
```

The answer goes back the same way. After a click or a text, the answer already
contains the new content of the window, so the AI does not have to look again.

An AI program that can make HTTP calls does not need the bridge. It talks to the
agent directly:

```
  Your own program ---- HTTP + token ----> 127.0.0.1:8765 ----> Windows
```

---

## 2. The current setup with Claude

### 2.1 What you need

- Windows 11 and an account that can give admin rights. Windows 10 was not tried.
- The Claude desktop app, signed in.
- The programs in the `dist` folder. If they are missing, build them:

```powershell
cd C:\path\to\pc-agent
powershell -ExecutionPolicy Bypass -File scripts\build.ps1
```

Building needs Rust. The script uses the GNU toolchain if it is installed, so no
Microsoft build tools are needed. It also downloads a speech model of about
150 MB, which is only used for speech recognition on the PC itself (see 4.7).
`-SkipVoice` builds only the agent.

### 2.2 First start, step by step

**Step 1. Quit Claude completely.** Right-click its icon next to the clock and
choose Quit. Closing the window is not enough. Claude reads its settings only
when it starts.

**Step 2. Connect Claude (only once).**

```powershell
powershell -ExecutionPolicy Bypass -File scripts\connect-claude.ps1
```

This writes two files, explained in 2.3 and 2.6.

**Step 3. Start the agent and the voice program.**

```powershell
powershell -ExecutionPolicy Bypass -File scripts\start.ps1
```

Windows asks for admin rights. Click **Yes**. At the end you should see:

```
Agent running, admin rights: True
Voice ready: press the shortcut key to start and stop listening.
```

**Step 4. Open Claude** and ask: *"Which tools do you have from pc-agent?"* It
should name `powershell`, `see`, `do`, `find_files`, `screenshot` and `guide`.

Do step 3 before step 4. The bridge needs `token.txt`, and the first run of
`start.ps1` creates that file.

**Every day after that:** run `start.ps1` after you sign in to Windows. Nothing
starts by itself unless you use the installer (2.7).

| Command | What it does |
|---|---|
| `scripts\start.ps1` | Starts both programs, or restarts them |
| `scripts\start.ps1 -Stop` | Stops both |
| `scripts\start.ps1 -DebugLog` | Starts with detailed logs |
| `scripts\start.ps1 -Normal` | Starts without admin rights |
| `scripts\start.ps1 -Port 9000` | Uses another port. Run `connect-claude.ps1 -Port 9000` too |

### 2.3 How Claude finds the agent

`connect-claude.ps1` adds this to Claude's settings file,
`%APPDATA%\Claude\claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "pc-agent": {
      "command": "C:\\path\\to\\pc-agent\\dist\\pc-agent.exe",
      "args": ["mcp", "--dir", "C:\\path\\to\\pc-agent\\dist", "--port", "8765"]
    }
  }
}
```

The old file is kept next to it as `claude_desktop_config.json.before-pc-agent`.
There is **no token** in this file. The bridge reads it from `token.txt` in the
`--dir` folder.

What happens when Claude starts:

1. Claude runs the command above. That is the bridge.
2. Claude asks the bridge which tools it has. The bridge answers that by itself,
   so the tools show up even if the agent is not running yet.
3. When the AI uses a tool, the bridge sends the request to the agent and passes
   the answer back.
4. If the agent is not running, the AI is told: *"The agent on this PC is not
   running. Ask the person to start it"*.

### 2.4 The local server and the token

The agent is a small web server on `127.0.0.1`, port `8765`. That address means
"this PC only". Other computers cannot reach it.

`start.ps1` creates the token the first time: 32 random bytes, written as 64
characters in `dist\token.txt`. The agent does not start without a token, or
with one shorter than 16 characters.

To change the token:

1. Delete `dist\token.txt`.
2. Run `scripts\start.ps1`. It creates a new one.
3. Quit Claude completely and open it again, because the bridge reads the token
   only when it starts.

Important files in the `dist` folder:

| File | Meaning |
|---|---|
| `token.txt` | The secret token |
| `voice.json` | Settings of the voice program |
| `agent-audit.log` | A short line for every request, always on |
| `DEBUG` | If this file exists, detailed logs are written |
| `agent-debug.log`, `voice.log` | Detailed log of the agent; log of the voice program |
| `agent-error.txt` | Why the agent could not start, for example a missing token |
| `STOP` | If this file exists, the agent refuses everything |
| `new\` | Put new versions of the programs here; `start.ps1` moves them into place |

These environment variables are optional and go before the files:

| Variable | Default | Meaning |
|---|---|---|
| `AGENT_TOKEN` | not set | The token itself |
| `AGENT_TOKEN_FILE` | `token.txt` in the `--dir` folder | Another token file |
| `AGENT_BIND` | `127.0.0.1:8765` | Address and port. Keep it on `127.0.0.1` |
| `AGENT_AUDIT_LOG`, `AGENT_STOP_FILE` | in the `--dir` folder | Other places for these files |
| `AGENT_PS_POOL` | `2` | How many PowerShells wait ready (1 to 8) |

### 2.5 How it gets admin rights

Claude itself never gets admin rights. Only the agent and the voice program do:

```
 start.ps1 (normal) --> Windows asks "Yes / No" --> start.ps1 again, as admin
                                                      |--> pc-agent.exe serve   ADMIN
                                                      '--> pc-voice.exe         ADMIN

 Claude app (normal) --> pc-agent.exe mcp (normal) --> 127.0.0.1:8765 --> ADMIN agent
```

The agent runs every command it receives with its own rights. So a request from
Claude, which has normal rights, is carried out as admin.

Three details:

- **Apps still open with your normal rights.** When the AI opens Notepad or a
  browser with the `do` tool, it gets normal rights. Programs that need admin
  rights by themselves (installers, Task Manager) get them, and so does a step
  with `"admin":true`. The code is in `src/launch.rs`. This does **not** apply to
  `Start-Process` inside a PowerShell command: that starts programs as admin.
- **The voice program needs admin rights too.** Otherwise Windows hides the key
  from it while an admin window is in front.
- **Windows permission prompts and the lock screen cannot be controlled**, not
  even as admin. The AI gets a message that says so.

To check the rights, look at `"admin"` in the answer of `/system` (section 3).

### 2.6 The Copilot key and the voice

`pc-voice.exe` does not send your voice anywhere. It presses the voice button in
the Claude app for you, and Claude does the listening.

What happens when you press the **Copilot key** (or **Ctrl+Alt+M**):

1. The Copilot key arrives in Windows as Win+Shift+F23. `pc-voice` catches it, so
   Copilot does not open (`watch_keys` in `voice/src/ui.rs`).
2. It asks the agent to open Claude and to pick the chat mode.
3. It checks if the open chat can use this PC. If not, it starts a new chat and
   sends a short first message.
4. It clicks "Use voice mode" and waits until Claude listens. The sun gets a red
   light. Your own window comes back to the front.
5. You talk to Claude. Claude uses the tools through the bridge as described
   above.
6. You press the key again. The voice stops, the sun disappears and Claude's
   window closes, unless you were already working in that window. Claude goes on
   running next to the clock. The same happens when Claude ends the voice by itself.

The voice program finds buttons by their **exact names**. These names are settings
in `dist\voice.json`. `connect-claude.ps1` writes these values:

| Setting | Value for Claude | Meaning |
|---|---|---|
| `hotkey` | `copilot, ctrl+alt+m` | Keys that switch the voice on and off |
| `app`, `window` | `Claude`, `Claude` | What to open, and a word in the window title |
| `mode` | `radio Claude` | A control to pick first |
| `voice_start` | `button Use voice mode` | Turns the voice on |
| `voice_stop` | `button Stop`, `button Cancel` | The first one means "it is listening". The others mean "still connecting" |
| `chat_ready` | `button <YOUR-PC-NAME>, Connected` | Shown when the chat can use this PC |
| `chat_new` | `link New` | Starts a new chat |
| `chat_first` | a short text | The first message in a new chat |
| `wake`, `text_box` | `claude`, … ; `text box` | Only used for speech recognition on the PC itself (4.7) |
| `agent` | `127.0.0.1:8765` | Where the agent is |

Other settings you can add by hand:

| Setting | Default | Meaning |
|---|---|---|
| `answer_stop` | empty | The button that ends a running answer, for Claude `button Stop response`. Esc twice presses it. The script does **not** set this one |
| `close_window` | `true` | Close the app's window when the voice stops |
| `look` | `sun` | `sun`, `moon`, `crescent` or `planet` |
| `circle_when_off` | `false` | Show the symbol while the voice is off, too |
| `place` | `[]` | Where you dragged the symbol |

Run `start.ps1` again after a change in `voice.json`.

### 2.7 Starting by itself (optional)

`scripts\install.ps1`, run in an admin PowerShell, installs everything in
`C:\ProgramData\PcAgent` and starts both programs with admin rights each time you
sign in, without a question from Windows. It also publishes the agent in your
private Tailscale network. Add `-SkipTailscaleServe` if you do not want that.

After installing, run `connect-claude.ps1` again. It uses the installed folder if
there is one. `scripts\uninstall.ps1` removes everything again.

> The installer was not run for this guide. The setup described here runs from
> the `dist` folder.

---

## 3. Tools and HTTP calls

There are two ways to ask for the same things:

| MCP tool | HTTP call | What it does |
|---|---|---|
| `powershell` | `POST /exec` | Runs a command |
| `see` | `GET /see` | Shows a window as text |
| `do` | `POST /do` | Clicks, types and so on, and shows the new screen |
| `find_files` | `GET /fs/find` | Finds files by name |
| `screenshot` | `GET /screenshot` | Takes a picture |
| `guide` | `GET /guide` | Returns the instructions for the AI |

One difference: with MCP, the window the AI works in comes to the front once and
stays there. With plain HTTP calls the agent works behind your windows. Add
`"front":true` to a `/do` request if you want to watch.

### 3.1 Try it yourself

Start the agent first. Then open a normal PowerShell window and run this. Use the
same window for all examples below.

<!-- test:setup -->
```powershell
$dir   = "C:\path\to\pc-agent\dist"
$url   = "http://127.0.0.1:8765"
$token = (Get-Content "$dir\token.txt" -Raw).Trim()
$h     = @{ Authorization = "Bearer $token"; "X-Client" = "my-test" }

Invoke-RestMethod "$url/health" -Headers $h
```

You should see `ok`, the version and the name of the PC. This one shows more,
including whether the agent has admin rights:

<!-- test -->
```powershell
Invoke-RestMethod "$url/system" -Headers $h
```

`X-Client` is a name for your program. The agent remembers for each name which
window it worked in last. Give every program its own name, but **not** `voice`:
that name belongs to the voice program, and "Esc twice" does not stop it.

### 3.2 `powershell`: run a command

<!-- test -->
```powershell
$body = '{"command":"Get-Date -Format yyyy"}'
Invoke-RestMethod "$url/exec" -Method Post -Headers $h -ContentType "application/json" -Body $body
```

Answer:

```json
{"ok":true,"exit_code":0,"stdout":"2026","stderr":"","timed_out":false,"duration_ms":52}
```

Always look at `ok` first. If it is `false`, `stderr` says why.

| Field | Default | Meaning |
|---|---|---|
| `command` | needed | The command |
| `cwd` | the agent's folder | Folder to run it in |
| `timeout_secs` | 120, at most 3600 | The command is stopped after this time |
| `session` | none | A name. Commands with the same name share variables and the folder |
| `shell` | `powershell` | Also `cmd`, `pwsh`, `bash`, `sh` |
| `max_output` | 30000 | Longer output is shortened |

### 3.3 `see`: read a window

The next examples use Character Map, a small program that is part of Windows.

<!-- test -->
```powershell
Start-Process charmap -WindowStyle Minimized
Start-Sleep 2
Invoke-RestMethod "$url/see?window=charmap" -Headers $h
```

Answer (shortened):

```
WINDOW "Character Map" (charmap) open
e1434 edit Characters to copy :
e1435 button Select
e1436 button Copy
e1443 link Help
```

Each line has a **ref** (`e1436`), a **kind** (`button`) and a **name** (`Copy`).
The AI uses the ref or the name to click. The numbers are different every time.

Show only some lines with `find`. `|` means "or":

<!-- test -->
```powershell
Invoke-RestMethod "$url/see?window=charmap&find=copy|help" -Headers $h
```

`window` can be a word from the title, the name of the program, a window number,
or `mouse` for the window under the mouse pointer. Without `window` you get the
window this client used last, or the one in front.

### 3.4 `do`: click and type

<!-- test -->
```powershell
$body = '{"window":"charmap","steps":[
  {"do":"type","on":"Characters to copy","text":"Hello"},
  {"do":"click","on":"Copy"}
]}'
Invoke-RestMethod "$url/do" -Method Post -Headers $h -ContentType "application/json" -Body $body
```

Answer (shortened):

```
1 ok type: typed into e1434 Characters to copy :
2 ok click: ...
WINDOW "Character Map" (charmap) open
e1434 edit Characters to copy : = Hello
...
```

This example puts "Hello" on your clipboard. One request can have 1 to 50 steps. They run in order and stop at the first
failure. **`/do` answers with status 200 even when a step failed**, so read the
text: a failed step starts with `FAILED` and says what to do instead.

| Step | Example |
|---|---|
| `open` | `{"do":"open","app":"notepad"}` (a program, a file or a web address) |
| `click` | `{"do":"click","on":"Send"}`, also with `"double":true` or `"button":"right"` |
| `type` | `{"do":"type","on":"Search","text":"cats","enter":true}` |
| `key` | `{"do":"key","keys":"ctrl+s"}` |
| `wait` | `{"do":"wait","for":"Saved","secs":10}` |
| `scroll` | `{"do":"scroll","dir":"down"}` |
| `drag` | `{"do":"drag","shot":3,"from":[200,300],"to":[400,300]}` |
| `run` | `{"do":"run","command":"Get-Date"}` |
| `see` | `{"do":"see","find":"total"}` |
| `focus`, `minimize`, `maximize`, `restore`, `close` | `{"do":"close"}` |

If the box had text in it that you had not sent yet, the agent puts it back after it
has sent the message of the AI.

**Waiting.** `{"do":"wait","for":"Saved"}` waits for a text. Without `for`, the step ends
as soon as the window has changed and is calm again, and `secs` is the longest time.
Add `"full":true` to always wait all of it.

### 3.5 `find_files`: find files by name

<!-- test -->
```powershell
Invoke-RestMethod "$url/fs/find?name=timesheet .xlsx" -Headers $h
```

All words must be in the file name. `|` means "or". It searches your user folder; add
`&folder=C:\` to search somewhere else. Folders that programs keep for themselves, such as
`AppData`, `node_modules` and `.git`, are left out.

### 3.6 `screenshot`: take a picture

<!-- test -->
```powershell
Invoke-WebRequest "$url/screenshot?window=charmap&format=jpeg" -Headers $h -OutFile "$env:TEMP\shot.jpg" -UseBasicParsing
```

Without `window` you get the whole screen. Without `format=jpeg` you get JSON with
the picture as base64 text and a number called `shot`. With that number the AI can
click in the picture: `{"do":"click","shot":3,"x":120,"y":80}`.

Text from `see` is faster and cheaper for the AI. Pictures are for drawings, videos
and apps that show no text.

Close Character Map again:

<!-- test -->
```powershell
$body = '{"window":"charmap","steps":[{"do":"close"}]}'
Invoke-RestMethod "$url/do" -Method Post -Headers $h -ContentType "application/json" -Body $body
```

### 3.7 `guide`: instructions for the AI

<!-- test -->
```powershell
Invoke-RestMethod "$url/guide" -Headers $h
```

This is the text of `docs/AI_GUIDE.md`. It is short and written for weaker models
too. An AI should read it once before it starts.

### 3.8 The same through MCP

MCP requests go to `POST /mcp` as JSON-RPC messages. AI apps do this for you. By
hand it looks like this:

<!-- test -->
```powershell
$body = '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"powershell","arguments":{"command":"Get-Date -Format yyyy"}}}'
(Invoke-RestMethod "$url/mcp" -Method Post -Headers $h -ContentType "application/json" -Body $body).result.content.text
```

### 3.9 Other calls

| Call | Body or query |
|---|---|
| `GET /windows` | `all=1` for all windows |
| `GET /fs/list`, `GET /fs/read` | `path` (reads files up to 1 MB) |
| `POST /fs/write` | `path`, `content`, `append` |
| `POST /fs/mkdir` | `path` |
| `POST /fs/move` | `from`, `to` |
| `POST /fs/delete` | `path`, `recursive` |
| `GET /processes`, `POST /process/kill` | `pid` for the second one |

`/observe`, `/ui-tree`, `/uia-tree`, `/click`, `/type` and `/key` are from an older
version. Do not use them for new programs.

### 3.10 Status codes

| Code | Meaning |
|---|---|
| 200 | The agent answered. Still check `ok` or look for `FAILED` |
| 202 | An MCP notification was received. It has no answer |
| 400 | Something is wrong with the request; the text says what |
| 401 | The token is missing or wrong |
| 404 | This address does not exist |
| 405 | `GET /mcp`: the agent only answers `POST` there |
| 409 | `see` failed, or the person pressed Esc twice |
| 503 | The `STOP` file exists |

---

## 4. Connecting other AI agents

### 4.1 What works today

The agent does not know or care which AI is asking. Only the setup script and the
voice settings are made for Claude.

- **WORKS TODAY**: the code supports it, and it was tried on this project's PC.
- **SHOULD WORK**: the code supports what the client's own documentation asks
  for, but this client was not tried.
- **NEEDS CODE CHANGES**: does not work with the current code.

| Your AI | How to connect | Status |
|---|---|---|
| Claude desktop app | Bridge, section 2 | **WORKS TODAY** |
| Other apps on this PC that start local MCP servers (Claude Code, Codex, Cursor, VS Code, Gemini CLI, LM Studio) | Bridge, 4.2 | **SHOULD WORK** |
| Apps on this PC that connect to an MCP server by address | `http://127.0.0.1:8765/mcp`, 4.3 | **SHOULD WORK**, with one limit |
| Your own program or agent that makes HTTP calls | 4.4 | **WORKS TODAY** |
| A local model in Ollama | A small loop program, 4.5 | The loop was tested with a stand-in for the model. **SHOULD WORK** with a real one |
| An AI program on another computer of yours | Tailscale, 4.6 | **SHOULD WORK** |
| AI services in the cloud that call your PC (such as ChatGPT connectors) | 4.6 | **NEEDS CODE CHANGES** |
| Clients that only know the older "SSE" kind of MCP | – | **NEEDS CODE CHANGES** |
| A web page that calls the agent from the browser | – | **NEEDS CODE CHANGES**, and better not to do it |
| Another chat app with the Copilot key | `voice.json`, 4.7 | Settings only, if its buttons have readable names. Not tried |
| A chat app that has no tools at all | – | Cannot control the PC. The voice program can type into it, but the AI needs a way to call the agent |

### 4.2 MCP clients, through the bridge (recommended)

If your AI app can start a local MCP server (also called "stdio"), use the bridge.
It is the best choice because:

- the token does not appear in the app's settings,
- the tools show up even when the agent is not running,
- each app gets its own client name automatically.

Every client needs the same two facts:

```
command:    C:\path\to\pc-agent\dist\pc-agent.exe
arguments:  mcp   --dir   C:\path\to\pc-agent\dist
```

Add `--port` and a number only if you changed the port. Start the agent with
`start.ps1` first, and restart the AI app after you change its settings.

The formats below come from each product's own documentation. They can change, so
check the link if something does not work.

**Claude Code** ([documentation](https://code.claude.com/docs/en/mcp)): a file
`.mcp.json` in your project folder.

```json
{
  "mcpServers": {
    "pc-agent": {
      "type": "stdio",
      "command": "C:\\path\\to\\pc-agent\\dist\\pc-agent.exe",
      "args": ["mcp", "--dir", "C:\\path\\to\\pc-agent\\dist"]
    }
  }
}
```

**Codex** ([documentation](https://developers.openai.com/codex/mcp)): the file
`.codex\config.toml` in your user folder. The single quotes keep the backslashes
as they are.

```toml
[mcp_servers.pc-agent]
command = 'C:\path\to\pc-agent\dist\pc-agent.exe'
args = ['mcp', '--dir', 'C:\path\to\pc-agent\dist']
tool_timeout_sec = 600
```

Codex waits 60 seconds for a tool by default. The last line gives long commands
more time.

**Cursor** ([documentation](https://cursor.com/docs/mcp)): the file
`.cursor\mcp.json` in your user folder. **LM Studio**
([documentation](https://lmstudio.ai/docs/app/mcp)): Install > Edit mcp.json. It
says that it follows Cursor's format.

```json
{
  "mcpServers": {
    "pc-agent": {
      "command": "C:\\path\\to\\pc-agent\\dist\\pc-agent.exe",
      "args": ["mcp", "--dir", "C:\\path\\to\\pc-agent\\dist"]
    }
  }
}
```

**Gemini CLI**
([documentation](https://github.com/google-gemini/gemini-cli/blob/main/docs/tools/mcp-server.md)):
the file `.gemini\settings.json` in your user folder. Use the same `mcpServers`
block as for Cursor, next to what is already in the file. Leave its `trust` setting
off, so that it asks before it uses a tool.

**VS Code with Copilot**
([documentation](https://code.visualstudio.com/docs/copilot/reference/mcp-configuration)):
a file `.mcp.json` in the workspace folder. Use the block for Claude Code and add
`"tools": ["*"]` after `args`.

**Test the bridge without an AI.** This should print one long line with the tools:

<!-- test:bridge -->
```powershell
'{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | & "$dir\pc-agent.exe" mcp --dir $dir
```

### 4.3 MCP clients, by address

Some clients want a web address instead of a command. Use:

```
Address:  http://127.0.0.1:8765/mcp
Type:     "http" or "streamable HTTP"  (not "SSE")
Header:   Authorization: Bearer <TOKEN>
Header:   X-Client: <a name for this app>
```

Without `X-Client`, all such apps share the name `mcp`, and one app can change the
window another one is working in.

Do not write the token into the settings file if the client can read it from an
environment variable. This sets one for your account. It is a second copy of the
token, so set it again when you change the token. Open the AI app again afterwards:

```powershell
$token = (Get-Content "C:\path\to\pc-agent\dist\token.txt" -Raw).Trim()
[Environment]::SetEnvironmentVariable("PC_AGENT_TOKEN", $token, "User")
```

Codex, in `config.toml`:

```toml
[mcp_servers.pc-agent]
url = "http://127.0.0.1:8765/mcp"
bearer_token_env_var = "PC_AGENT_TOKEN"
http_headers = { "X-Client" = "codex" }
tool_timeout_sec = 600
```

Cursor, in `mcp.json`:

```json
{
  "mcpServers": {
    "pc-agent": {
      "url": "http://127.0.0.1:8765/mcp",
      "headers": {
        "Authorization": "Bearer ${env:PC_AGENT_TOKEN}",
        "X-Client": "cursor"
      }
    }
  }
}
```

**One limit.** The [MCP rules](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports)
ask a server to check the `Origin` header. The agent does not do that. Only the token
protects it from web pages that try to call it.

### 4.4 Agents that can only make HTTP calls

**WORKS TODAY.** Your agent needs three things:

1. **The address and the token.** Let your program read `token.txt` and add the
   header itself. Do not put the token in the text that the AI model sees.
2. **The instructions.** Put the answer of `GET /guide` in the system prompt. It
   explains `/exec`, `/see` and `/do` to the model.
3. **A loop**: the model asks for a call, your program makes the call and gives the
   answer back to the model, until the model is done.

Rules for the HTTP part:

- Send `Content-Length`. Requests in pieces ("chunked") are refused with 400.
- The body is JSON in UTF-8, at most 10 MB.
- Send your own `X-Client` name, but not `voice`.
- Give your HTTP client a longer timeout than the command (`timeout_secs`).
- If an answer contains `STOPPED`, end the loop and wait for the person.

A complete request looks like this:

```
POST /exec HTTP/1.1
Host: 127.0.0.1:8765
Authorization: Bearer <TOKEN>
X-Client: my-agent
Content-Type: application/json
Content-Length: 22

{"command":"Get-Date"}
```

### 4.5 Local models

A model on your own PC cannot call anything by itself. Something has to stand
between the model and the agent.

**Option A: an app that does it for you.** LM Studio can use MCP servers with local
models. See 4.2.

**Option B: a small program of your own.** This one connects a model in
[Ollama](https://docs.ollama.com/capabilities/tool-calling) to the agent. It asks
you before every step. It is written in Python only because that makes a short
example; it is not part of the project.

```python
# local_agent.py - let a local model (Ollama) use this PC through pc-agent.
# Usage: python local_agent.py "Which 5 processes use the most memory?"
import json, os, sys, urllib.request

MODEL = os.environ.get("MODEL", "<A-MODEL-THAT-CAN-USE-TOOLS>")
OLLAMA = os.environ.get("OLLAMA", "http://localhost:11434") + "/api/chat"
AGENT = "http://127.0.0.1:8765"
TOKEN = os.environ["PC_AGENT_TOKEN"]      # never write the token into this file

def post(url, body, headers={}):
    data = json.dumps(body).encode()      # a complete body: pc-agent needs Content-Length
    req = urllib.request.Request(url, data, {"Content-Type": "application/json", **headers})
    with urllib.request.urlopen(req, timeout=600) as r:
        return json.loads(r.read() or b"{}")

def mcp(method, params={}):
    # X-Client gives this program its own "current window". Do not use the name "voice".
    answer = post(AGENT + "/mcp", {"jsonrpc": "2.0", "id": 1, "method": method, "params": params},
                  {"Authorization": "Bearer " + TOKEN, "X-Client": "local-model"})
    if "error" in answer:
        return {"content": [{"type": "text", "text": "FAILED: " + answer["error"]["message"]}]}
    return answer["result"]

# The tools come from pc-agent itself. The picture tool is left out: many local
# models cannot look at pictures, and "see" gives them the screen as text.
tools = [{"type": "function", "function": {"name": t["name"], "description": t["description"],
                                           "parameters": t["inputSchema"]}}
         for t in mcp("tools/list")["tools"] if t["name"] != "screenshot"]
guide = mcp("tools/call", {"name": "guide", "arguments": {}})["content"][0]["text"]
messages = [{"role": "system", "content": guide}, {"role": "user", "content": sys.argv[1]}]

for _ in range(25):                       # a limit, so a confused model cannot go on forever
    reply = post(OLLAMA, {"model": MODEL, "messages": messages, "tools": tools, "stream": False})["message"]
    messages.append(reply)
    if not reply.get("tool_calls"):
        print(reply["content"])
        break
    for use in reply["tool_calls"]:
        name, args = use["function"]["name"], use["function"]["arguments"]
        print("->", name, json.dumps(args)[:200])
        if input("   Allow this? [y/N] ").strip().lower() != "y":
            text = "The person said no to this step."
        else:
            result = mcp("tools/call", {"name": name, "arguments": args})
            text = "\n".join(c["text"] for c in result["content"] if c["type"] == "text")
        messages.append({"role": "tool", "tool_name": name, "content": text})
else:
    print("Stopped after 25 rounds.")
```

Run it like this. The token is only in this PowerShell window:

```powershell
$env:PC_AGENT_TOKEN = (Get-Content "C:\path\to\pc-agent\dist\token.txt" -Raw).Trim()
$env:MODEL = "<A-MODEL-THAT-CAN-USE-TOOLS>"
python local_agent.py "Which 5 processes use the most memory?"
```

Tips for small models:

- Choose a model that supports tool calling. Others only talk about the tools.
- Start with PowerShell tasks. They are easier than clicking.
- The guide, the tools and the window texts need space. If the model forgets its
  task, give it a larger context size.
- Other model servers may use slightly different names. Servers that copy the
  OpenAI format usually send `arguments` as text (use `json.loads` on it) and want
  a `tool_call_id` in the tool message instead of `tool_name`.

### 4.6 Agents on another computer or in the cloud

`127.0.0.1` can only be reached from this PC.

**Your own other computer: SHOULD WORK.** Put both computers in the same
[Tailscale](https://tailscale.com) network and run `tailscale serve --bg 8765` on
this PC (the installer does the same). The address is then
`https://<name of this PC in Tailscale>/mcp`, or `/exec`, `/see` and so on, with the
same token header. Only your own Tailscale network can reach it.

**A cloud service: NEEDS CODE CHANGES.** The service has to reach your PC over the
internet, and it has to be able to log in. The
[documentation for custom MCP servers in ChatGPT](https://developers.openai.com/api/docs/guides/developer-mode),
for example, lists OAuth and "no authentication", but no fixed token header.
PC agent only knows the fixed token. So you would need:

- OAuth in `handle()` in `src/main.rs`, or a separate gateway in front of it,
- a safe public HTTPS address.

> **Never** solve this by removing the token check. Anyone who finds the address
> would have admin rights on your PC.

### 4.7 The Copilot key with another chat app

The voice program can work with other apps through `voice.json`. There are two ways.
Both were built to work with any app, but only Claude has been used for real.

**Way 1: the app has its own voice mode.** You need the exact names of its buttons.
Open the app and list them (`$url` and `$h` are from 3.1):

```powershell
Invoke-RestMethod "$url/see?window=<WORD-IN-THE-TITLE>&find=button" -Headers $h
```

Do this twice: once with the voice off and once with it on. Write the kind and the
name, without the ref: `e12 button Start voice` becomes `button Start voice`.

```json
{
  "hotkey": "copilot, ctrl+alt+m",
  "app": "<NAME-IN-THE-START-MENU>",
  "window": "<WORD-IN-THE-TITLE>",
  "mode": "",
  "voice_start": "button <NAME-OF-THE-START-BUTTON>",
  "voice_stop": ["button <NAME-WHILE-LISTENING>", "button <NAME-WHILE-CONNECTING>"],
  "chat_ready": "",
  "chat_new": "",
  "chat_first": "",
  "answer_stop": "",
  "agent": "127.0.0.1:8765"
}
```

- The first name in `voice_stop` must be the button that is there while the app
  listens. Leave the second one out if the app has none.
- With `chat_ready` empty, the program does not check if the chat can use the PC.
- The names depend on the language of the app.

**Way 2: the app has no voice mode.** Set `"voice_start": ""`. The program then uses
the microphone itself, turns your speech into text on this PC, types it into the
app and presses Enter:

```json
{
  "hotkey": "copilot, ctrl+alt+m",
  "app": "<NAME-IN-THE-START-MENU>",
  "window": "<WORD-IN-THE-TITLE>",
  "text_box": "text box",
  "mode": "",
  "voice_start": "",
  "wake": ["computer"],
  "ask_first": ["delete", "send", "buy"],
  "agent": "127.0.0.1:8765"
}
```

- You say "Computer, open the calculator". Sentences without the wake word are
  ignored. `"wake": []` sends everything it hears.
- Commands with a word from `ask_first` are only sent after you say "yes".
- The speech model only knows English.
- `dist\pc-voice.exe --test-mic | Out-Host` shows what it understands, without
  sending anything.

Save `voice.json`, then run `scripts\start.ps1`. A setting with a wrong name stops
the voice program with a message that names the mistake.

---

## 5. What is specific to Claude in the code

### 5.1 The short answer

Very little. The agent (`src/`) has no code that only works with Claude. The
connection to Claude is in **one script and one settings file**.

### 5.2 Where to look

| Where | What is made for Claude | What to do for another agent |
|---|---|---|
| `scripts/connect-claude.ps1`, first half (`$running`) | Checks that the Claude app is closed, by its process name and folder | Use the process name of the other app |
| `scripts/connect-claude.ps1`, "voice -> Claude" (`$new`) | The names of Claude's buttons, the first message and the wake words | Use the values of the other app (4.7) |
| `scripts/connect-claude.ps1`, "Claude -> this PC" | The path and format of `claude_desktop_config.json` | Write the settings file of the other app (4.2) |
| `dist/voice.json` | The result of the script | Can be edited by hand |
| `voice/src/main.rs`, `defaults()` | **Not** Claude: the built-in values are for an app called "Muse". They count for every setting that is missing in `voice.json` | Change them only if you want other built-in values |
| `voice/src/main.rs`, `link()` and `new_chat()` | The idea that a chat must be "connected" to the PC comes from the Claude app | Nothing. Empty `chat_ready` or `chat_new` turns it off |
| `voice/src/main.rs`, `voice()` | Expects one button while listening and other buttons while connecting | Change it if the other app uses the same button name for "start" and "stop" |
| `voice/src/main.rs`, `hush()` | Presses the button that ends an answer (`answer_stop`) | Nothing. Empty turns it off |
| `voice/src/agent.rs`, `pick()` | Picks a mode, for Claude `radio Claude` | Nothing. An empty `mode` turns it off |
| `voice/src/agent.rs`, `find()` and `exact()` | Finds buttons by their exact names | Change it if the app's buttons have no names |
| `src/main.rs` (`HELP`), `scripts/start.ps1`, `src/launch.rs`, tests | Claude is only mentioned in help texts, comments and test examples | Nothing |
| `scripts/install.ps1`, last lines | Prints a hint that names "Muse" | Only a text |

These parts work for every agent: `src/bridge.rs`, `src/mcp.rs`, all HTTP calls,
`docs/AI_GUIDE.md`, "Esc twice", the logs, and `voice/src/mic.rs`, which asks Windows
whether an app is using the microphone.

### 5.3 Common changes

**A setup script for another app.** Copy `connect-claude.ps1` to, for example,
`connect-other.ps1`. Change the three parts named in the table. Keep the functions
`Read-Settings`, `Set-Value` and `Save-Settings`; they work for any JSON settings
file and keep what is already in it. For a TOML file (Codex) you need to write the
text yourself.

**Other instructions for the AI.** Change `docs/AI_GUIDE.md`. The short text that MCP
clients get at the start is under `"initialize"` in `handle()` in `src/mcp.rs`. Both
are built into the exe, so build again after a change.

**A new tool.** In `src/mcp.rs`, describe it in `tools()` and carry it out in `run()`.
If it should also work over HTTP, add the address in `handle()` in `src/main.rs`.

**Clients that send requests in pieces ("chunked").** `read_request()` in
`src/http.rs` refuses them. The code that puts the pieces together would go there.

**Clients that need an event stream (SSE).** This is a larger change. `serve()` in
`src/main.rs` and `respond()` in `src/http.rs` send one complete answer per request.
Use the bridge if the client allows it.

**Logging in with OAuth.** Also a larger change. The token check is at the top of
`handle()` in `src/main.rs`, with `token_matches()`.

### 5.4 Building after a change

Running programs cannot be overwritten, and the bridge counts too:

1. Run `scripts\start.ps1 -Stop`.
2. Quit the AI app completely.
3. Run `scripts\build.ps1`.
4. Run `scripts\start.ps1`, then open the AI app.

---

## 6. Security

**In one sentence: whoever has the token has admin rights on this PC.** Use this
setup on a test PC, not on one with your bank, private mail or main accounts.

### The token

- Never put it in a chat, a document, a screenshot or a Git commit.
- **Every program that runs under your account can read `token.txt`.** Such a program
  can then use the agent to get admin rights without a question from Windows. This is
  the price of a setup without prompts.
- `start.ps1` does not limit who can read `token.txt` in the `dist` folder. It gets
  the permissions of the folder. The installer does limit them. Check the file with:

```powershell
icacls "C:\path\to\pc-agent\dist\token.txt"
```

  You should see only yourself, `SYSTEM` and `Administrators`. To remove everyone
  else:

```powershell
icacls "C:\path\to\pc-agent\dist\token.txt" /inheritance:r /grant:r "$(whoami):F" "*S-1-5-32-544:F" "*S-1-5-18:F"
```

- If the token may have leaked, make a new one (2.4).

### This PC only

- The agent listens on `127.0.0.1`. Do not change `AGENT_BIND` to `0.0.0.0` or a
  network address: the connection is not encrypted, so the token could be read on the
  way.
- For access from your other computers use Tailscale (4.6). Never open port 8765 in
  the firewall or router.
- `scripts/setup-ssh.ps1` is a separate way in over SSH. It gives admin access to the
  key that is written in the script. Do not run it before you have put in your own
  public key.

### Stopping the AI

| Way | What it does |
|---|---|
| **Esc twice, quickly** (within half a second) | You hear a sound. What is running stops, and nothing new starts for 10 seconds. The AI is told that you stopped it. The voice is turned off too |
| **A file named `STOP`** in the `dist` folder | The agent refuses every new request until you delete the file. A command that is already running goes on |
| **`scripts\start.ps1 -Stop`** | Ends the agent and the voice program |

Good to know about Esc twice:

- It only counts while an AI is working, or up to a minute after. Otherwise Esc is
  just Esc.
- If an admin window is in front, it only works when the agent runs as admin.
- It cannot undo what was already done.
- After 10 seconds the AI could start again. It is told not to, but that is an
  instruction, not a lock. Use the `STOP` file if you want to be sure.

### Let the AI app ask you

PC agent does not ask before it does something. The guide tells the AI to ask before
it deletes, sends or buys something, but an AI can ignore that. The real question
"allow this?" comes from your AI app. Keep it on, above all for a new or weak model.

Also remember that the AI reads what is on the screen. A web page or an email can
contain text that tries to give the AI orders.

### What is recorded

- `agent-audit.log` contains every request and the full text of every PowerShell
  command, so do not put passwords in commands. Text typed with `do` is left out.
- With the `DEBUG` file, the logs also contain what was on the screen. Delete
  `DEBUG` and the logs when you are done.
- With Claude's voice, your speech goes to Claude's servers. With speech recognition
  on the PC (4.7, way 2), the sound stays on the PC, and the text goes to the chat app.

---

## 7. Troubleshooting

**First check: does the agent answer?** Run the first example in 3.1.

- It answers: the agent is fine. The problem is in the AI app or its settings.
- "Unable to connect": the agent is not running. Run `scripts\start.ps1`.
- 401 or 503: see the table.

### The agent

| Problem | Cause | What to do |
|---|---|---|
| "The agent on this PC is not running" | The bridge works, the agent does not | Run `scripts\start.ps1` |
| 401 "unauthorized" | Wrong or old token | Restart the AI app after a token change. Check that no `AGENT_TOKEN` variable is set |
| 503 "agent stopped via STOP file" | The `STOP` file exists | Delete `dist\STOP` |
| `start.ps1` says "The agent does not answer" | Often the `STOP` file; or the agent could not start | Delete `STOP`; read `agent-error.txt` and the end of `agent-audit.log` |
| "Something else already uses port 8765" | Another copy is running, maybe an installed one | Stop it, or use `-Port` for both `start.ps1` and `connect-claude.ps1` |
| "Admin rights: False" | Started with `-Normal`, or by hand | Run `scripts\start.ps1` and click Yes |
| "No admin rights were given" | You clicked No, or the question timed out | Run it again and click Yes |
| 400 "chunked bodies are not supported" | Your HTTP library sends the body in pieces | Send the whole body at once, with `Content-Length` |
| `curl` behaves strangely in PowerShell | In Windows PowerShell, `curl` is another command | Write `curl.exe`, or use `Invoke-RestMethod` |
| Building fails because a file is in use | The agent or the bridge is still running | Follow 5.4 |

### The AI app

| Problem | Cause | What to do |
|---|---|---|
| The AI does not see the tools | The app was not fully closed, or the settings have a mistake | Quit it next to the clock and open it again. Check the path and the double backslashes in the JSON file. For Claude, look in `%APPDATA%\Claude\logs` for files that start with `mcp` |
| The tools are missing after the first setup | There was no `token.txt` yet when the app started the bridge | Run `start.ps1`, then restart the app |
| The AI still sees old tool descriptions after an update | The old bridge is still running | Quit the app completely and open it again |
| The AI says it cannot control the PC | It does not know that it has tools | Say: "Use the pc-agent tools. Read the guide first." |
| Long commands end too early | The time limit of the command or of the app | Raise `timeout_secs`, and the tool timeout in the app |

### Clicking and typing

| Message | Meaning | What to do |
|---|---|---|
| "Nothing called … here. Closest: …" | No control has this name | Use a name from the list in the message |
| "ADMIN WINDOW" | This window has admin rights and the agent does not | Run `start.ps1` without `-Normal` |
| "The PC is locked or showing a Windows permission prompt" | No program can click there | Unlock the PC or answer the prompt yourself |
| "STOPPED" | You pressed Esc twice | Wait 10 seconds, then tell the AI to go on |
| A list of windows instead of an answer | Several windows match the name | Use the number of the right window as `window` |
| Little or no text from an app | The app does not share its text with Windows | Try `screenshot` |

### The voice

Look in `dist\voice.log` first. It says what happened at each key press.

| Problem | Cause | What to do |
|---|---|---|
| The key does nothing | `pc-voice` is not running, or `hotkey` does not contain `copilot` | Run `start.ps1`; check `voice.json` |
| "shows no "button Use voice mode" to press" | The app is still loading, or its button has another name after an update or in another language | List the buttons (4.7) and correct `voice_start` |
| Every key press starts a new chat | `chat_ready` does not match what the app shows | List the buttons in a chat that is connected, and correct `chat_ready` |
| "may STILL BE LISTENING" | The stop button was not found, or did not work | Stop the voice in the app's window; check `voice_stop` |
| "there is no setting called …" | A typing mistake in `voice.json` | Correct the name |
| It hears nothing (speech recognition on the PC) | The microphone is muted or blocked | Settings > Privacy > Microphone. Test with `pc-voice.exe --check-mic` |

### Detailed logs

If none of this helps:

1. Run `scripts\start.ps1 -DebugLog`.
2. Repeat what went wrong, once.
3. Read the end of `dist\agent-debug.log` and `dist\voice.log`. Every request, step
   and answer is there, with the time it took.
4. Delete `dist\DEBUG` afterwards. These logs contain what was on your screen, so read
   them before you send them to anyone.
