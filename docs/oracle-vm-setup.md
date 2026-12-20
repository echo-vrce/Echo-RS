# Set up an Echo-RS game server host on Oracle Cloud (for an AI agent)

Give this file to your coding agent. It sets up a 24/7 EchoVRCE game server
host on an Oracle Cloud **Always Free** ARM VM, running
[Echo-RS](https://github.com/echo-vrce/Echo-RS) as a systemd service.

**Agent:** do the steps in order and check each one before moving on. Ask the
user for anything marked **(user)**. Never print or commit the account file or
anything else holding a token.

## What you end up with

- Ubuntu 24.04 (aarch64) VM, `VM.Standard.A1.Flex`.
- `echo-rust-server` in `~/echo-rust-server/`, run by the systemd unit `echo`.
- Game servers on UDP 6792 and up (one port per game server), registered with
  EchoVRCE using the host's Discord-linked account.
- Live control through the named pipe `/run/echo-ctl` and a status file at
  `/run/echo/status.json`.

## 1. Create the VM (user, in the Oracle console)

1. Make an Oracle Cloud account (a card is needed for verification; Always
   Free resources are not charged).
2. Compute → Instances → Create instance:
   - Image: **Canonical Ubuntu 24.04** (not Minimal).
   - Shape: **Ampere → VM.Standard.A1.Flex**, 2 OCPU / 12 GB is plenty (Always
     Free allows up to 4 OCPU / 24 GB in total). If you see "out of capacity",
     try another availability domain or a smaller shape. Make sure the shape
     is still **A1**: some domains have no A1, and the console can quietly
     switch you to a paid shape such as E5.Flex.
   - Networking: a public subnet with **Assign a public IPv4 address** ticked.
   - SSH keys: upload your public key, or download the generated private key.
3. Note the VM's **public IP**.
4. Networking → the VM's VCN → Security Lists → Default → **Add Ingress Rule**:
   source `0.0.0.0/0`, protocol **UDP**, destination ports **6792-6856**.

A 2 OCPU VM uses about 6% of one core with two players in a lobby, so this size
has plenty of headroom.

## 2. Open the ports on the VM itself

Oracle's Ubuntu image has its own iptables with a catch-all `REJECT` rule.
Insert the UDP rule **above** that rule; a rule appended after it never matches.

```bash
sudo apt-get update && sudo apt-get install -y unzip iptables-persistent
N=$(sudo iptables -L INPUT --line-numbers | awk '/REJECT/{print $1; exit}')
sudo iptables -I INPUT "$N" -p udp --dport 6792:6856 -j ACCEPT
sudo netfilter-persistent save
sudo iptables -S INPUT   # the udp 6792:6856 ACCEPT must come before the REJECT
```

EchoVRCE pings the host over UDP before it accepts it, so if these ports are
closed the host is refused.

## 3. Install the server

Use the newest release's **`echo-rust-server-linux-arm64.zip`**. The VM is ARM;
the x86_64 Linux build will not run on it.

```bash
mkdir -p ~/echo-rust-server/target/release && cd /tmp
curl -fsSLO https://github.com/echo-vrce/Echo-RS/releases/latest/download/echo-rust-server-linux-arm64.zip
unzip -o echo-rust-server-linux-arm64.zip -d ers
install -m 755 "$(find ers -type f -name echo-rust-server | head -1)" ~/echo-rust-server/target/release/echo-rust-server
~/echo-rust-server/target/release/echo-rust-server --version
```

(Building from source also works: install Rust with rustup, then run
`cargo build --release` in a clone. In a non-interactive SSH session, run
`. ~/.cargo/env` first; cargo isn't on PATH otherwise.)

## 4. Sign in the host account (user)

The server registers as the host's EchoVRCE account, signed in with Discord.
The account needs the server host role in the Discord guild(s) it will host for.

1. On a desktop PC, open the Echo-RS **launcher** (`echo-server-launcher`, in
   the release's `echo-rust-server-windows.zip`) and sign in with Discord (it shows a code to approve on
   echovrce.com). It writes `echovrce-account.json` next to the launcher.
2. Copy that file to the VM and lock it down:
   ```bash
   mkdir -p ~/.config/echo-rs
   # scp echovrce-account.json ubuntu@<VM IP>:~/.config/echo-rs/account.json
   chmod 600 ~/.config/echo-rs/account.json
   ```
   The server rewrites this file each time it renews its token. A token unused
   for 30 days expires; then sign in again and copy the file over again.
3. Check it, and see which guilds it can host for:
   ```bash
   ~/echo-rust-server/target/release/echo-rust-server --account-file ~/.config/echo-rs/account.json --list-guilds
   ```

## 5. systemd service

`/etc/echo-args.env` holds the settings (replace `<VM IP>`):

```bash
ERS_ARGS="--backend echorelay --bind 127.0.0.1:7790 --udp-port 6792 --max-instances 4 --min-idle 4 --frame-hz 120 --region default --no-upnp --status-file /run/echo/status.json --public-ip <VM IP> --cheat-checks log --account-file /home/ubuntu/.config/echo-rs/account.json"
ERS_LOG=info
```

- `--max-instances`: how many game servers (one UDP port each, counting up
  from 6792). Keep `--min-idle` at least 2.
- `--guilds ID1,ID2`: host only for those Discord guilds. Leave it out to
  host for every guild where the account has the host role.
- `--allocate-only`: stay out of public matchmaking; serve only `/allocate`
  and `/create`.
- Run `echo-rust-server --help` to see every option.

`/etc/systemd/system/echo-ctl.socket`:

```ini
[Unit]
Description=Echo Rust Server commands (frame-hz, servers, drain)

[Socket]
ListenFIFO=/run/echo-ctl
SocketMode=0600
Service=echo.service

[Install]
WantedBy=sockets.target
```

`/etc/systemd/system/echo.service`:

```ini
[Unit]
Description=Echo Rust Server (EchoVRCE game servers)
After=network-online.target
Wants=network-online.target
Requires=echo-ctl.socket

[Service]
User=ubuntu
WorkingDirectory=/home/ubuntu/echo-rust-server
EnvironmentFile=/etc/echo-args.env
Environment=NO_COLOR=1
ExecStart=/home/ubuntu/echo-rust-server/target/release/echo-rust-server $ERS_ARGS
Sockets=echo-ctl.socket
StandardInput=socket
StandardOutput=journal
StandardError=journal
RuntimeDirectory=echo
Restart=on-failure
RestartSec=5
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
```

Start it:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now echo-ctl.socket
sudo systemctl start echo        # add `enable` too if it should start at boot
journalctl -u echo -f            # look for "registering on EchoVRCE's token route"
cat /run/echo/status.json        # game servers, lobbies, players
```

## 6. Running it

- Change settings: edit `/etc/echo-args.env`, then `sudo systemctl restart echo`.
  **A restart drops everyone in a match**, so do it when it's empty.
- Live commands, without a restart:
  `echo "frame-hz 120" | sudo tee /run/echo-ctl`, or `drain` to stop taking new
  matches.
- Update: repeat step 3 (stop the service first, or restart it afterwards,
  again only when nobody is playing).
- Logs: `journalctl -u echo --since "-1h"`. Every 30 s, each player gets a `link`
  line with ping, loss and relay delay.
