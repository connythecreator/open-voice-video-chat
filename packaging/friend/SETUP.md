# ovvc friend build (Linux x86_64)

This folder is a text-only test build of ovvc, with the GUI, the local daemon and the CLI. I used it for the two-machine text smoke test and the daemon and CLI tests, so text, DMs, replies, edits, deletes, search and attachments are the parts I am asking you to try. Voice and video are not part of this test build, so a voice channel will show as not implemented rather than opening a call.

The build is Linux x86_64 only. If you are on Windows, this folder will not run, and the Windows fork is a separate build.

## 1. Start it

Extract the folder somewhere you can write to, then run:

```text
./start-ovvc.sh
```

The GUI starts its own daemon, so you do not need a terminal command, a system service or a separate setup step. The first launch opens the setup page.

## 2. First run, the person who hosts

1. Enter a display name and press `[ next ]`.
2. On the commune step, keep `[ start a commune ]` and name the commune, for example `late night devs`.
3. Pick a theme if you want one, then keep pressing `[ next ]` through the remaining steps.
4. Press `[ finish ]` on the review step.

Setup creates your identity and the commune, brings the commune online on TCP 41000 and opens the invite window. The invite code is the whole invitation, so press `[ copy ]` and send it to me out of band. The commune has to stay online while I join.

## 3. First run, the friend who joins

1. Run `./start-ovvc.sh` on your machine.
2. Enter your display name, keep pressing `[ next ]` to the commune step, then choose `[ join a friend ]`.
3. Paste the invite code I sent and press `[ join ]`.
4. Finish the remaining steps. The commune opens on `# general`.

You can also join later from the top bar `[join]`, or from `[ open setup again ]` in settings, preferences.

## 4. Same network and different networks

The machine hosting the commune listens on a fixed TCP port, 41000. A friend on the same network can use the local address that the invite already contains. If you are on different networks then the router in front of the host has to forward TCP 41000 to that machine, and the host should open settings, network and put the public IP or DNS name into `public invite address` as a multiaddress, for example:

```text
/ip4/203.0.113.5/tcp/41000
/dns4/example.net/tcp/41000
```

The home router here has no UPnP or NAT-PMP, so that forward is a manual router rule and ovvc cannot open it for you. The relay address field is for a relay you run yourself, the daemon supports a relay circuit, but this package ships no relay service, so leave it empty unless you have one.

## 5. What to try

- Read and send in `# general`, and use `[+ channel]` to make another channel.
- Click a name in the member list on the right, then `[ message ]` in the profile to open a DM.
- Hover a message and use `[ reply ]`, `[ react ]` or `[ more ]`, and `[ more ]` has edit and delete for your own messages.
- Type in `find:` at the top and press enter to search the current commune.
- Use `[ attach ]` above the composer to stage a file by path, then send the message.
- The `[T]` button on the current-user card opens preferences and the theme picker, and `[M]` collapses the member panel.
- Settings has user, v2, network, preferences and plugins tabs, with a global detail level from simple to advanced to expert.

## 6. If something goes wrong

- Close the window, check no other copy is running against the same account, and start it again. The GUI brings the commune back online next launch.
- The CLI in `bin/ovvc` is there for diagnostics, `./bin/ovvc doctor` prints the local checks.
- Your data is under `~/.local/share/ovvc` and your settings are under `~/.config/ovvc`. Delete those two folders to start from a fresh identity, and note that this also deletes the local message store.
- An invite is a bearer code, anyone who holds it can join, so send it privately.
