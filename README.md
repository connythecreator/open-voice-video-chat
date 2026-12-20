# ovvc

ovvc is a private, peer-to-peer chat and calling app. Create a space for your
friends or community, talk in text, voice and video, and keep the data on the
devices that use it. There is no central service to sign up to, no advertising
and no telemetry.

## Your data stays yours

- **No account.** Your identity is created on your device. There is no email
  address or phone number to hand over.
- **No cloud.** Messages, files and calls travel between members, not through a
  company's servers. Each member keeps their own copy of a space and can use it
  without a central service.
- **Your keys stay with you.** Voice and video are end-to-end encrypted, and
  their keys use post-quantum key agreement alongside today's algorithms.
  Every message is signed by its author with a hybrid post-quantum signature,
  so another member cannot quietly change it and a future quantum computer
  does not undo that check.
- **Post-quantum protection is the default.** There is no switch to turn on:
  calls use hybrid post-quantum key agreement and messages carry hybrid
  post-quantum signatures.
- **An optional server is still yours.** A community can run a server to host a
  copy of a space and help members connect, but no server is required and it
  never holds your private keys. If a community uses one, that server stores a
  copy of the space's history, so choose who runs it.
- **You decide what to keep.** Deleting a space removes its local copy from your
  device; other members keep theirs.
- **No tracking.** No analytics, no profiling and no ads.
- **Open source.** The whole app is GPL-3.0-or-later, so you can inspect what it
  does or build it yourself.

## What you can do

- **Spaces and channels.** Make a space (a *commune* in the app), organise it
  into categories and channels, and talk in threads, replies and mentions.
- **Find what was said.** Search the history, react to messages, edit or delete
  your own, and share files.
- **Friends and direct messages.** Keep a friends list and talk one to one.
- **Voice.** Join a voice channel, mute or deafen, use push-to-talk or voice
  activity, adjust input sensitivity, and turn on the noise gate, automatic
  gain and echo cancellation. There is a microphone test and per-person volume.
- **Video and screen sharing.** Use your camera at different sizes and frame
  rates, share a screen or a window, and include the sound from what you share.
  Streamer mode hides personal detail while you are on stream.
- **Roles and moderation.** Give members roles, control who can see or post in
  a channel, and use kick, ban, timeout and message cleanup when needed.
- **Make it yours.** Choose a theme, a density and a text size, and see how your
  device is connected on the network map.
- **Bring an IRC client.** An optional gateway lets a normal IRC client join a
  space, with its own token and TLS for remote connections.

## How it fits together

Each space is a shared history that its members keep in sync directly. Someone
invites you with a code, your device joins, and from then on it holds its own
copy. If members cannot reach each other directly, an optional server can relay
the connection. That server is a convenience, not a home for your account or
your keys.

## Status

ovvc 0.5 is an alpha. Linux is the tested platform; Windows support is in
progress. Features and interfaces can still change. A few controls are still
being finished: an indefinite ban has no unban action yet, and the policy views
are read-only.

## Learn more

- Building from source and contributing: [CONTRIBUTING.md](CONTRIBUTING.md)
- Security policy: [SECURITY.md](SECURITY.md)
- Design notes for developers: [Architecture](docs/ARCHITECTURE.md) and
  [Protocol](docs/PROTOCOL.md)

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
