# Deployment checklist

For the day the test PC is on and in front of me. Target: under 30 minutes.

## Before touching the PC

- [ ] Confirm the repo's GitHub Actions run is green and download the
      `pc-agent-windows-x64` artifact (contains `pc-agent.exe`).
- [ ] Decide the client device that will call the agent and make sure it can
      join the same tailnet.

## On the PC

- [ ] Power on, sign in, plug in (disable sleep while testing).
- [ ] Install Tailscale, sign in, note the MagicDNS name
      (`tailscale status`).
- [ ] Clone or copy this repo onto the PC; put `pc-agent.exe` in the repo
      root.
- [ ] Admin PowerShell:
      `powershell -ExecutionPolicy Bypass -File scripts\install.ps1`
- [ ] Confirm the script prints `Health OK` and the tailnet HTTPS URL.
- [ ] Optional second layer:
      `powershell -ExecutionPolicy Bypass -File scripts\setup-ssh.ps1`
- [ ] In the Tailscale admin console, restrict access so only the intended
      client device can reach this PC.

## From the client

- [ ] Join the tailnet and approve the device.
- [ ] Store the agent token in the client's secret store. Never paste it in
      chat, commit it, or put it in a plain config file. Read it from
      `C:\ProgramData\PcAgent\token.txt` on the PC itself.
- [ ] `GET /health` — expect `ok: true` and the PC hostname.
- [ ] `GET /system` — confirm user, OS and home path are the test account.
- [ ] `POST /exec` with `hostname; whoami` — confirm identity.
- [ ] `POST /fs/write` a test file, `GET /fs/read` it back, delete it.
- [ ] Wrong-token request — expect `401`.
- [ ] Create the `STOP` file, call `/health` — expect `503`; remove it.
- [ ] Check `agent-audit.log` contains every call above.
- [ ] Reboot the PC, sign in, repeat `/health` — confirms the logon task.

## Creating the GitHub repo from the PC (local gh route)

If `gh` is signed in on the PC, the agent can create and push this repo
itself through `/exec`, because the GitHub token never leaves the PC:

```powershell
gh auth status
gh repo create pc-agent --private --source . --remote origin --push
```

This is the route to use when an AI assistant's cloud-side GitHub app cannot
create repositories on a personal account: run `gh` where the login already
lives, on the owner's own machine.

## After it works

- [ ] Snapshot/backup the PC in its known-good state.
- [ ] Keep personal accounts signed out of the test PC.
- [ ] Record the MagicDNS name and where the token lives (not the token).
