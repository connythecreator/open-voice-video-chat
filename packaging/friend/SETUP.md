# ovvc friend build (Linux x86_64)

This folder is a text-only test build of ovvc, with the GUI, the local daemon and the CLI. I used it for the two-machine text smoke test and the daemon and CLI tests, so text, DMs, replies, edits, deletes, search and attachments are the parts I am asking you to try. Voice and video are not part of this test build, so a voice channel will show as not implemented rather than opening a call.

The build is Linux x86_64 only. Native Windows is a separate fork, but Windows 11 and WSLg-enabled Windows 10 can run this Linux package in WSL2. See the WSL section below.

This package is built on Ubuntu 22.04, so it needs glibc 2.35 or newer. That covers Ubuntu 22.04 and Ubuntu 24.04, including the same versions in WSL. Ubuntu 20.04 has glibc 2.31 and cannot run it.

## 1. Install and start it

Extract the tarball, then run the installer from the extracted folder. Use `bash install.sh` so it still starts if the execute bit was not preserved when the tarball was copied:

```text
tar xzf ovvc-friend-linux-x86_64.tar.gz
cd ovvc-friend-linux-x86_64
bash install.sh
```

The installer checks that this is Linux x86_64 and that glibc is 2.35 or newer, verifies the package files, installs into `~/.local/opt/ovvc-friend`, creates `~/.local/bin/ovvc-friend` and a desktop entry, and prints the host and join steps. It does not use root and does not touch the message store. Start it with:

```text
ovvc-friend
```

If `~/.local/bin` is not on your `PATH`, run `~/.local/bin/ovvc-friend` directly or open the ovvc desktop entry. The GUI starts its own daemon, so you do not need a system service or a separate command. The first launch opens the setup page. The installer prints a short runtime-library hint if your desktop is missing a Wayland, X11, EGL, GL or Vulkan package; the app itself needs a normal graphical Linux session.

## 2. First run, the person who hosts

1. Enter a display name and press `[ next ]`.
2. On the commune step, keep `[ start a commune ]` and name the commune, for example `late night devs`.
3. Pick a theme if you want one, then keep pressing `[ next ]` through the remaining steps.
4. Press `[ finish ]` on the review step.

Setup creates your identity and the commune, brings the commune online on TCP 41000 and opens the invite window. The invite code is the whole invitation, so press `[ copy ]` and send it to me out of band. The commune has to stay online while I join.

## 3. First run, the friend who joins

1. Run `ovvc-friend` on your machine. This is the installed launcher at `~/.local/bin/ovvc-friend`, not `./start-ovvc.sh` in the extracted folder.
2. Enter your display name, keep pressing `[ next ]` to the commune step, then choose `[ join a friend ]`.
3. Paste the invite code I sent and press `[ join ]`.
4. Finish the remaining steps. The commune opens on `# general`.

You can also join later from the top bar `[join]`, or from `[ open setup again ]` in settings, preferences.

## 4. WSL2 on Windows

Use WSL Ubuntu 22.04 or 24.04 with WSLg. Ubuntu 20.04 is glibc 2.31 and cannot run this package. Check with `lsb_release -a` or `getconf GNU_LIBC_VERSION`; the glibc version must be 2.35 or newer.

Do not extract or run the package from `/mnt/c`, or another Windows drive. WSL does not preserve the execute bit there, so scripts and binaries fail with `permission denied`. Copy the tarball into your WSL home, extract it there and install it:

```text
cp /mnt/c/Users/<you>/Downloads/ovvc-friend-linux-x86_64.tar.gz ~
cd ~
tar xzf ovvc-friend-linux-x86_64.tar.gz
cd ovvc-friend-linux-x86_64
bash install.sh
```

The installer detects WSL, checks for a WSLg display and creates a Windows Desktop `ovvc.cmd` shortcut when it can find your Windows user. After installing, the start command is `~/.local/bin/ovvc-friend`, either in the WSL terminal or through that shortcut. Do not use `./start-ovvc.sh` from the extracted folder on a Windows drive. The GUI opens through WSLg. If no window appears, update WSLg or use an X server.

Joining a host works outbound from WSL. If the WSL machine is the host, forward TCP 41000 from Windows to the WSL address and set the public invite address, for example:

```text
netsh interface portproxy add v4tov4 listenport=41000 listenaddress=0.0.0.0 connectport=41000 connectaddress=<WSL-IP>
```

Run that in an Administrator PowerShell, allow TCP 41000 in Windows Firewall, and use Tailscale inside WSL if the router cannot forward the port. Native Windows parity is not part of this package.

## 5. Same network and different networks

The machine hosting the commune listens on a fixed TCP port, 41000. A friend on the same network can use the local address that the invite already contains. If you are on different networks then the router in front of the host has to forward TCP 41000 to that machine, and the host should open settings, network and put the public IP or DNS name into `public invite address` as a multiaddress, for example:

```text
/ip4/203.0.113.5/tcp/41000
/dns4/example.net/tcp/41000
```

The home router here has no UPnP or NAT-PMP, so that forward is a manual router rule and ovvc cannot open it for you. The relay address field is for a relay you run yourself, the daemon supports a relay circuit, but this package ships no relay service, so leave it empty unless you have one.

## 6. What to try

- Read and send in `# general`, and use `[+ channel]` to make another channel.
- Click a name in the member list on the right, then `[ message ]` in the profile to open a DM.
- Hover a message and use `[ reply ]`, `[ react ]` or `[ more ]`, and `[ more ]` has edit and delete for your own messages.
- Type in `find:` at the top and press enter to search the current commune.
- Use `[ attach ]` above the composer to stage a file by path, then send the message.
- The `[T]` button on the current-user card opens preferences and the theme picker, and `[M]` collapses the member panel.
- Settings has user, v2, network, preferences and plugins tabs, with a global detail level from simple to advanced to expert.

## 7. If something goes wrong

- Close the window, check no other copy is running against the same account, and start it again. The GUI brings the commune back online next launch.
- The CLI in `~/.local/opt/ovvc-friend/bin/ovvc` is there for diagnostics, `~/.local/opt/ovvc-friend/bin/ovvc doctor` prints the local checks. If it reports a missing `GLIBC_x.y`, your system is older than glibc 2.35 and needs Ubuntu 22.04 or 24.04.
- Your data is under `~/.local/share/ovvc` and your settings are under `~/.config/ovvc`. Delete those two folders to start from a fresh identity, and note that this also deletes the local message store.
- An invite is a bearer code, anyone who holds it can join, so send it privately.
