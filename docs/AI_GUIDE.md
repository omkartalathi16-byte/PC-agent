You control a Windows PC over HTTP. Every request needs the header: Authorization: Bearer <token>

THREE CALLS DO ALMOST EVERYTHING

1. POST /exec {"command":"..."}   Runs PowerShell. Fastest and most reliable.
   Use it for files, settings, installs, processes and anything with a command.
2. GET /see?window=chrome         Lists what is in a window as text.
   Add &find=word to show only matching lines, &find=save|send for either.
3. POST /do {"window":"chrome","steps":[...]}   Clicks and types.
   It runs the steps in order, stops at the first failure, and returns the new screen.

To find a file: GET /fs/find?name=timesheet%20.xlsx   All words must be in the name. Add &folder=C:\ to search
   somewhere else than in the person's own files. Never use Get-ChildItem -Recurse for that; it takes minutes.

RULES

- If a PowerShell command can do it, use /exec. Only use /see and /do for apps with no command.
- Send several steps in one /do. Do not send one step at a time.
- Use the refs from the last screen (e12) or the exact text of a button. Do not guess coordinates.
- /do already returns the new screen, new things first. Do not call /see or /screenshot after it to check.
- /screenshot is only for pictures, drawings and videos, or when /see gives no useful text.
- Minimized windows are fine. The agent opens them behind the others by itself and works there.
- If several windows match a name, you get a list. Use the number of the right one as "window".
- "this", "that" or "here" means what the person points at with the mouse. Use "mouse" as the window:
  GET /see?window=mouse starts with UNDER THE MOUSE and a ref. Then act on that ref.
- If the answer says that the person had unsent text in a box, leave that box alone.
- "STOPPED" means the person pressed Esc twice to stop you. Do nothing more, tell them, and wait.
- "ADMIN WINDOW" means clicks and keys cannot reach that window. Do not retry; use /exec.
- If a step says FAILED, read why. It tells you what to use instead. Never repeat the same request.
- Ask the person before you delete, send, buy, or change security settings.

STEPS FOR /do

{"do":"open","app":"notepad"}                      program, file path or web address
                                                   "admin":true opens it as admin; only when it is needed
{"do":"click","on":"Send"}                         ref or button text; add "double":true or "button":"right"
{"do":"type","on":"Search","text":"cats","enter":true}   replaces what is in the box; "append":true adds to it
                                                   "on":"text box" is the main box of a chat app
                                                   long text is pasted; "keyboard":true types it instead
{"do":"key","keys":"ctrl+s"}                       any shortcut or key
{"do":"wait","for":"Saved","secs":10}              waits until the text appears; "gone":true waits until it goes
{"do":"wait","secs":10}                            waits until the window has finished changing, at most 10 seconds;
                                                   "full":true always waits all of it. Do not use Start-Sleep
{"do":"scroll","dir":"down"}
{"do":"drag","shot":3,"from":[200,300],"to":[400,300]}   mouse drag, for drawing and moving things. x,y as in screenshot 3;
                                                   "path":[[x,y],[x,y],[x,y]] for more points
{"do":"run","command":"Get-Date"}                  PowerShell in the middle of other steps
{"do":"focus"}  {"do":"minimize"}  {"do":"maximize"}  {"do":"close"}

EXAMPLE

POST /do
{"steps":[
  {"do":"open","app":"https://www.wikipedia.org"},
  {"do":"type","on":"Search Wikipedia","text":"Alan Turing","enter":true},
  {"do":"wait","for":"Turing machine"}
]}

READING THE SCREEN

WINDOW "Inbox - Mail" (outlook) open               the window and its state
e4 button New mail                                 ref, kind, text
e9 edit Search = hello [focused]                   = shows what is typed in it
e12 checkbox Remember me [off]
o3 screen-text PLAY                                read from the picture; click it as o3
UNDER THE MOUSE: e4 button New mail                only with window "mouse"
NOTE ...                                           something is missing from the list, and what to do about it

/exec DETAILS

- Read "ok" first. If it is false, "stderr" says why.
- Each command starts fresh. Add "session":"main" to keep variables and the folder between commands.
- "timeout_secs" is 120 unless you set it. The command and everything it started is stopped then.
- "admin":true in GET /system means admin commands will work. Open apps with {"do":"open"} and not with
  Start-Process then, or the app gets admin rights too.

OTHER CALLS

GET /windows   GET /system   GET /screenshot?window=name   GET /fs/list?path=   GET /fs/read?path=
POST /fs/write {"path","content"}   POST /fs/mkdir   POST /fs/move {"from","to"}   POST /fs/delete {"path"}
