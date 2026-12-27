# Turning off ssh password login

Bots try passwords on every public server around the clock. Once you log in
with a key, the server doesn't need passwords any more, and turning them off
closes that door.

Vibe shows a **Password login is on** tip (Settings → Connection, on the
host's row, and Settings → Server setup) when the server you are connected to
with a key still offers `password` or `keyboard-interactive` logins. Vibe
works this out from the server's `Permission denied (…)` method list, so the
check needs no root.

## Linux servers: the button

**Turn off password login** runs a script in a setup terminal on the server.
You answer the `sudo` prompt there. The script:

1. Stops unless `~/.ssh/authorized_keys` holds a key, so you can't lock
   yourself out. It also stops if `sudo` fails.
2. Stops, and prints the manual steps below, if `/etc/ssh/sshd_config` has no
   `Include /etc/ssh/sshd_config.d/*.conf` line. It never edits that file.
3. Stops if `sudo sshd -t` already fails.
4. Writes `/etc/ssh/sshd_config.d/00-vibe-no-passwords.conf`:

   ```
   PasswordAuthentication no
   KbdInteractiveAuthentication no
   ```

   The `00-` prefix matters: sshd keeps the first value it reads, and
   cloud-init's `50-cloud-init.conf` often says `PasswordAuthentication yes`.
5. Checks the result with `sudo sshd -t` and `sudo sshd -T`. If either shows a
   problem, it deletes the file again and stops.
6. Reloads (not restarts) ssh: `sudo systemctl reload ssh || sudo systemctl
   reload sshd`. Open ssh sessions, Vibe's included, stay connected.

To undo it:

```sh
sudo rm /etc/ssh/sshd_config.d/00-vibe-no-passwords.conf
sudo systemctl reload ssh   # or: sudo systemctl reload sshd
```

## By hand (Linux without the Include line, macOS, BSD)

Keep your current ssh session open while you do this. If something goes
wrong, you can still fix it from there.

1. Edit `/etc/ssh/sshd_config` as root (`sudo nano /etc/ssh/sshd_config`).
2. Set these, changing the lines already there or adding them near the top:

   ```
   PasswordAuthentication no
   KbdInteractiveAuthentication no
   ```

   Older OpenSSH versions (before 8.7) call the second one
   `ChallengeResponseAuthentication`.
3. Check the file: `sudo sshd -t` must print nothing.
4. Reload ssh:
   - Linux: `sudo systemctl reload ssh` (or `sshd`)
   - macOS: `sudo launchctl kickstart -k system/com.openssh.sshd`
5. From another terminal, check that a password login is refused:
   `ssh -o PubkeyAuthentication=no -o PreferredAuthentications=password you@server`
   should answer `Permission denied (publickey)`.

## Windows (OpenSSH Server) and WSL

On Windows the file is `C:\ProgramData\ssh\sshd_config`. Edit it as
Administrator, set `PasswordAuthentication no`, then restart the service
from an elevated PowerShell with `Restart-Service sshd`. A WSL distro that
you reach through Windows' ssh server uses that Windows file, not the
distro's `/etc/ssh`.
