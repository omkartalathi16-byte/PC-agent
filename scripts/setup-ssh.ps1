# Run in an ADMIN PowerShell on the test laptop.
# Installs Windows OpenSSH Server, key-only auth for the agent key,
# firewall allows SSH only from the Tailscale range (100.64.0.0/10).
# Review before running. Undo: Stop-Service sshd; Disable-WindowsOptionalFeature
# is not needed - just stop/disable the sshd service and delete the firewall rule.

$ErrorActionPreference = 'Stop'

# 1. Install + start OpenSSH Server
Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0
Start-Service sshd
Set-Service -Name sshd -StartupType Automatic

# 2. Agent public key (public half only - safe to share)
$pubKey = 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICgmHwovf3ST4316v1Q0ztXYso4C6kxn4Irk+xh9iYrK'

# Admin users read keys from administrators_authorized_keys; standard users
# from %USERPROFILE%\.ssh\authorized_keys. Write both so either account works.
$adminKeys = "$env:ProgramData\ssh\administrators_authorized_keys"
if (-not (Test-Path $adminKeys) -or -not (Select-String -Path $adminKeys -SimpleMatch $pubKey -Quiet)) {
    Add-Content -Path $adminKeys -Value $pubKey
}
icacls $adminKeys /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null

$userSshDir = "$env:USERPROFILE\.ssh"
New-Item -ItemType Directory -Force -Path $userSshDir | Out-Null
$userKeys = "$userSshDir\authorized_keys"
if (-not (Test-Path $userKeys) -or -not (Select-String -Path $userKeys -SimpleMatch $pubKey -Quiet)) {
    Add-Content -Path $userKeys -Value $pubKey
}

# 3. Key-only auth: disable password logins in sshd_config
$config = "$env:ProgramData\ssh\sshd_config"
Copy-Item $config "$config.bak" -Force
$content = Get-Content $config
$content = $content -replace '^\s*#?\s*PasswordAuthentication\s+.*', 'PasswordAuthentication no'
$content = $content -replace '^\s*#?\s*PubkeyAuthentication\s+.*', 'PubkeyAuthentication yes'
if ($content -notmatch 'PasswordAuthentication no') { $content += 'PasswordAuthentication no' }
if ($content -notmatch 'PubkeyAuthentication yes') { $content += 'PubkeyAuthentication yes' }
Set-Content -Path $config -Value $content
Restart-Service sshd

# 4. Firewall: SSH only from Tailscale addresses, remove the broad default rule
Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue |
    Disable-NetFirewallRule
if (-not (Get-NetFirewallRule -DisplayName 'SSH from Tailscale only' -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -DisplayName 'SSH from Tailscale only' -Direction Inbound `
        -Protocol TCP -LocalPort 22 -RemoteAddress '100.64.0.0/10' -Action Allow | Out-Null
}

Write-Host 'Done. Tailscale name/IP of this laptop:'
if (Get-Command tailscale -ErrorAction SilentlyContinue) { tailscale status }
else { Write-Host 'Tailscale CLI not found - install Tailscale and sign in first.' }
