# Your own server, step by step

For a small group of friends, on a rented server or on a computer at home. You
should be comfortable with a Linux command line and your router's settings.

## What you need

- A Linux machine with an x86-64 processor (no ARM such as a Raspberry Pi yet) that stays on, with [Docker](https://docs.docker.com/engine/install/)
  (Compose v2 included), `git`, `openssl` and `curl`. 2 CPU cores and 2 GB of memory are plenty.
- A domain name that leads to it. For a connection whose address changes, a
  dynamic DNS name works (many routers keep one up to date).
- These ports, reachable from the internet:

| Port | For |
|------|-----|
| TCP 80 and 443 | web client, apps, certificate (Let's Encrypt) |
| UDP 10000-10100 | voice and screen sharing |
| TCP and UDP 3478, UDP 49152-49200 | only with `--public-ip`: TURN, for people in networks that block UDP |

### At home

- Forward the ports in the router to the machine, with the same port numbers on
  both sides, and give the machine a fixed address in your network.
- Check that you have a public IPv4 address: the one your router shows must be the one
  a "what is my IP" page shows. If they differ (DS-Lite or carrier-grade NAT), nobody
  can reach the machine over IPv4. Ask your provider for a public address, or
  use a small rented server.
- The name must lead to your connection itself. A proxy service in front of it
  (such as Cloudflare's orange cloud) or an HTTP tunnel does not carry voice.
- Some routers do not let you open your own public name from inside your network. If
  `https://<your name>` only fails at home, let your router or home DNS answer the
  name with the machine's address in your network. The voice server may then see that
  address too and no longer find the public one by the name. In that case give it a second
  name that your home DNS does not answer, or your fixed public address: set
  `VOICE_ADVERTISE_ADDRESSES=<second name or public address>,<address in your network>` in
  `infra/compose/.env` and run `(cd infra/compose && docker compose up -d)`.

## Set it up

```bash
git clone https://github.com/Detair/kaiku.git
cd kaiku
git checkout v<version>     # a release from the releases page
infra/scripts/setup.sh --domain chat.example.com --email you@example.com
```

Add `--public-ip <address>` if the machine has a fixed public address: this also
runs the TURN server. `infra/scripts/setup.sh --help` lists all options.

The script writes `infra/compose/.env` with fresh secrets and starts everything. Keep a
copy of that file somewhere else: without it a backup cannot be used in full. The
script does not install Docker, does not touch your firewall and never changes an
existing `.env`. If it stopped half-way (for example during the download), run
`infra/scripts/setup.sh --resume`: it keeps the `.env` and does the rest.

## Your account and your friends

1. Get the code for the first account:

   ```bash
   cd infra/compose
   docker compose exec server kaiku-admin setup-code
   ```

2. Open `https://<your name>` in a browser, choose **Register** and enter the code, a user
   name and a password. This account is the admin. Add a passkey or your phone within 30
   minutes, as the page asks, or the account is removed again.
3. Your friends get accounts from you ([creating accounts](creating-accounts.md)), or you
   open registration in the set-up wizard.
4. Install the apps from the [releases page](https://github.com/Detair/kaiku/releases) and
   enter exactly the name you set up, for example `chat.example.com`, as the server address.
   Passkeys do not work under another name of the same server.

## Check voice

Join a voice channel with somebody who is **not** in your network, for example a phone on
mobile data. If you see each other but hear nothing, the UDP ports do not arrive: check the
port forwarding and the firewall for UDP 10000-10100. If it works outside but not at home, check that
`VOICE_ADVERTISE_ADDRESSES` in `infra/compose/.env` holds the machine's current address in
your network, and run `docker compose up -d` after a change.

## Afterwards

- **Backups:** [Database backups](deployment.md#database-backups).
- **Updates:** the [upgrade playbook](../../ops/upgrade-playbook.md). Server and apps should have the same version.
- **All settings:** [Deployment](deployment.md) and [environment variables](../configuration/environment.md).
