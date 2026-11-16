# ovvc GUI copy inventory

Snapshot: `main` at `b4cd41d`, 2026-11-16. The GUI source was being edited by another agent during this capture, so line numbers can drift. Function names and field names are the stable identifiers.

This table is the baseline for the later GUI copy and layout update. It does not reword anything. Every string is copied from the source. Dynamic values are shown as `{name}`. A row marked **Copy TBD** is a screen or an extension that has no source string, so its sample text must not be treated as final copy.

Source abbreviations:

- `ui.rs` = `crates/ovvc-gui/src/ui.rs`
- `state.rs` = `crates/ovvc-gui/src/state.rs`
- `app.rs` = `crates/ovvc-gui/src/app.rs`
- `tray.rs` = `crates/ovvc-daemon/src/tray.rs`
- `theme-lib.rs` = `crates/ovvc-theme/src/lib.rs`
- `tui-ui.rs` = `crates/ovvc-tui/src/ui.rs`
- `tui-app.rs` = `crates/ovvc-tui/src/app.rs`
- `tui-voice.rs` = `crates/ovvc-tui/src/app/voice.rs`
- `cli-main.rs` = `crates/ovvc-cli/src/main.rs`

## 1. Top bar, alerts and chrome

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C001 | Brand | ui.rs:61 | `ovvc` | `tui-ui.rs:110` ` ovvc` | Constant |
| C002 | Brand separator | ui.rs:62 | `//` | `tui-ui.rs:113` ` // ` | Constant |
| C003 | Search label | ui.rs:70 | `find:` | None, the TUI uses slash commands | Constant |
| C004 | Search placeholder | ui.rs:75 | `...` | None | Placeholder |
| C005 | Members button | ui.rs:88 | `[members]` | `tui-ui.rs:125` `[members]` | Toggles the panel |
| C006 | Config button | ui.rs:95 | `[config]` | `tui-ui.rs:133` `[config]` | Opens settings |
| C007 | Daemon online | ui.rs:190 | `daemon:online` | `tui-ui.rs:116` `daemon:online` | Green |
| C008 | Daemon offline | ui.rs:192 | `daemon:offline` | `tui-ui.rs:118` `daemon:offline` | Red |
| C009 | Daemon tooltip, error with retries | ui.rs:197 | `{error} (reconnect attempts: {attempts})` | None | Dynamic |
| C010 | Daemon tooltip, error | ui.rs:198 | `{error}` | None | Dynamic |
| C011 | Daemon tooltip, normal | ui.rs:200 | `The GUI is a thin client of ovvc-daemon` | None | Constant |
| C012 | Alert class label, bug | ui.rs:120 | `! bug` | `tui-ui.rs:889` ` ! bug ` | Red |
| C013 | Alert class label, operational | ui.rs:121 | `! warning` | `tui-ui.rs:890` ` ! warn ` | Yellow |
| C014 | Alert class label, security | ui.rs:122 | `! security` | `tui-ui.rs:891` ` ! security ` | Magenta |
| C015 | Alert class label, policy | ui.rs:123 | `! policy` | `tui-ui.rs:892` ` ! policy ` | Cyan |
| C016 | Alert class label, user | ui.rs:124 | `! error` | `tui-ui.rs:893` ` ! error ` | Bright |
| C017 | Alert class label, none | ui.rs:125 | `! error` | `tui-ui.rs:894` ` ! error ` | Red fallback |
| C018 | Bug message with log | ui.rs:133 | `{message} (log: {path})` | `tui-ui.rs:897` same format | Only a bug names the log |
| C019 | Notice label | ui.rs:148 | `notice` | None, the TUI uses the status line | Accent |
| C020 | Dismiss button | ui.rs:171 | `[ dismiss ]` | None | Constant |

## 2. Guild tabs and status bar

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C021 | Add commune button | ui.rs:242 | `[+]` | `tui-ui.rs:173` `[+]` | Tooltip below |
| C022 | Add commune tooltip | ui.rs:242 | `Create a commune` | TUI `/new <name>` at `tui-app.rs:1537` | Constant |
| C023 | Join button | ui.rs:247 | `[join]` | `tui-ui.rs:175` `[join]` | Tooltip below |
| C024 | Join tooltip | ui.rs:248 | `Join a commune with an invite` | TUI `/join <code>` at `tui-app.rs:1536` | Constant |
| C025 | Guild tab | ui.rs:266 | `[{n}] {name}` | `tui-ui.rs:156` same format | Numbered commune |
| C026 | Guild unread suffix | ui.rs:268 | ` ({unread})` | `tui-ui.rs:158` same format | Appended |
| C027 | Net online | ui.rs:310 | `net:online` | `tui-ui.rs:940` ` online ` | Green |
| C028 | Net offline | ui.rs:310 | `net:offline` | `tui-ui.rs:946` connecting, `offline` | Red |
| C029 | Waiting for peers | ui.rs:324 | `waiting for peers` | None | Zero peers |
| C030 | One peer | ui.rs:325 | `1 peer` | None | Singular |
| C031 | Many peers | ui.rs:326 | `{n} peers` | None | Plural |
| C032 | DM status | ui.rs:335 | `dm:{name}` | `tui-ui.rs:934` ` dm:{name} ` | Dynamic |
| C033 | Commune status | ui.rs:341 | `commune:{name}` | `tui-ui.rs:935` same format | Dynamic |
| C034 | No commune | ui.rs:346 | `commune:-` | `tui-ui.rs:937` ` commune:- ` | Faint |
| C035 | Channel status | ui.rs:351 | `{glyph}{channel}` | `tui-ui.rs:965` same format | Dynamic |
| C036 | No channel | ui.rs:356 | `channel:-` | `tui-ui.rs:966` ` channel:- ` | Faint |
| C037 | Identity status | ui.rs:364 | `@{identity}` | `tui-ui.rs:987` `@{identity} ` | Faint |
| C038 | Anonymous identity | ui.rs:362 | `anonymous` | `tui-ui.rs:315` and 927 | Fallback |
| C039 | Daemon version | ui.rs:371 | `daemon {version}` | `tui-ui.rs:993` ` daemon {version} ` | Faint |
| C040 | Status separator | ui.rs:382 | `\|` | `tui-ui.rs` status bar uses separate spans | Constant |

## 3. Channel sidebar and member panel

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C041 | Sidebar heading, DM | ui.rs:408 | `-- dm @{name} --` | `tui-ui.rs:204` ` -- dm:{name} --` | Lowercase commune in the other branch |
| C042 | Sidebar heading, commune | ui.rs:409 | `-- {commune} --` | `tui-ui.rs:205` same format | Commune name lowercased |
| C043 | Invite button | ui.rs:417 | `[invite]` | `tui-ui.rs:215` ` [invite]` | Communes only |
| C044 | Join button | ui.rs:422 | `[join]` | `tui-ui.rs:217` `[join]` | Constant |
| C045 | Direct messages header | ui.rs:437 | `direct messages` | `tui-ui.rs:283` `direct messages` | Lowercased |
| C046 | No channels | ui.rs:446 | `-- no channels --` | `tui-ui.rs:224` ` -- no channels --` | Empty state |
| C047 | Empty category | ui.rs:473 | `-- empty --` | None | Empty state |
| C048 | Add channel | ui.rs:483 | `[+ channel]` | TUI `/newchannel [kind] <name> [in <category>]` at `tui-app.rs:1538` | Constant |
| C049 | Add category | ui.rs:489 | `[ + category ]` | TUI `/newcategory <name>` at `tui-app.rs:1540` | Constant |
| C050 | Sidebar identity | ui.rs:503 | `@{name}` | `tui-ui.rs:320` ` @{name}` | Bright |
| C051 | Offline identity | ui.rs:501 | `offline` | `tui-ui.rs:329` ` offline` | Fallback |
| C052 | Muted channel suffix | ui.rs:538 | ` [m]` | `tui-ui.rs:264` ` [m]` | Appended |
| C053 | Channel row label | ui.rs:542 | `{glyph} {name}` | `tui-ui.rs:272` same format | Glyph below |
| C054 | Unread count | ui.rs:550 | `[{unread}]` | `tui-ui.rs:269` ` [{count}]` | Yellow |
| C055 | Channel context menu | ui.rs:556 | `[channel settings]` | TUI `/renamechannel`, `/movechannel` | Context menu |
| C056 | Channel tooltip | ui.rs:562 | `{glyph} {name} ({kind})` | None | Constant format |
| C057 | DM row label | ui.rs:610 | `{marker} dm @{name}` | `tui-ui.rs:303` ` dm:{name}` | Presence marker |
| C058 | DM tooltip | ui.rs:623 | `direct message with {name}` | None | Constant |
| C059 | Presence menu label | ui.rs:634 | `{glyph} {label}` | `tui-ui.rs:428-431` online, away, dnd, offline | Menu button |
| C060 | Presence selected marker | ui.rs:646 | `*` | None | Menu prefix |
| C061 | Presence menu item | ui.rs:648 | `{marker} {glyph} {label}` | TUI `/presence <status>` at `tui-app.rs:1545` | Menu |
| C062 | Presence online | ui.rs:664 | `online` | `tui-ui.rs:428` | Label |
| C063 | Presence away | ui.rs:665 | `away` | `tui-ui.rs:429` | Label |
| C064 | Presence dnd | ui.rs:666 | `dnd` | `tui-ui.rs:430` | Label |
| C065 | Presence offline | ui.rs:667 | `offline` | `tui-ui.rs:431` | Label |
| C066 | Member panel heading, DM | ui.rs:693 | `direct message` | `tui-ui.rs:210` ` direct conversation` | DM |
| C067 | Member panel heading, commune | ui.rs:695 | `members {n}` | `tui-ui.rs:397` `members {n}` | Count |
| C068 | No members | ui.rs:701 | `-- no members --` | None | Empty state |
| C069 | Self marker | ui.rs:713 | `{name} (you)` | `tui-ui.rs:442` ` (you)` | Appended |
| C070 | Member profile tooltip | ui.rs:729 | `open profile` | TUI `/profile [member]` at `tui-app.rs:1556` | Constant |

## 4. Central transcript, search and empty states

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C071 | Forum placeholder | ui.rs:797 | `-- forum channel: no thread UI yet, text below is still signed and stored --` | `tui-ui.rs:599-604` similar wording | Yellow |
| C072 | Searching | ui.rs:814 | `-- searching --` | None | Muted |
| C073 | No matches | ui.rs:822 | `-- no matches --` | None | Muted |
| C074 | No matches hint | ui.rs:827 | `change the find text, or clear it to read the channel` | TUI `/search <text>` at `tui-app.rs:1543` | Faint |
| C075 | Loading older | ui.rs:849 | `-- loading older messages --` | `tui-ui.rs:616` ` loading older messages` | Loading state |
| C076 | Load older | ui.rs:860 | `[ load older ]` | `tui-ui.rs:620` `[ load older ]` | Button |
| C077 | No messages | ui.rs:881 | `-- no messages --` | `tui-ui.rs:780` `-- no messages --` | Empty state |
| C078 | No messages hint | ui.rs:886 | `say something to start the channel` | `tui-ui.rs:782` same string | Faint |
| C079 | Older history notice | ui.rs:945 | `that message is older than the loaded history; scroll up to load it` | `tui-ui.rs:538` `that message is no longer loaded; try /history` | Notice |
| C080 | Online count | ui.rs:1362 | `// {n} online` | `tui-ui.rs:476` `  // {online} online` | Only when more than one |
| C081 | Unread header | ui.rs:1373 | `[{n} unread]` | `tui-ui.rs:489` `[{unread} unread]` | Yellow |
| C082 | Channel button | ui.rs:1380 | `[channel]` | TUI `/channel <name>` at `tui-app.rs:1565` | Right aligned |
| C083 | Channel button tooltip | ui.rs:1381 | `rename, move or mute this channel` | TUI `/renamechannel`, `/movechannel` | Constant |
| C084 | Search results header | ui.rs:1397 | `{n} results` | None | Section header |
| C085 | Search hit | ui.rs:1427 | `{channel} <{name}>\n  {preview}` | TUI `/search` output, `/open <n>` at `tui-app.rs:1544` | Two lines |
| C086 | Search channel fallback | ui.rs:1421 | `#channel` | None | Fallback |
| C087 | Day rule | ui.rs:3464 | `{day}` | `tui-ui.rs:843` ` {day} ` | UTC date |
| C088 | New messages rule | ui.rs:3506 | `new messages` | `tui-ui.rs:855` ` new messages ` | Yellow |

## 5. Message rows and context menu

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C089 | Edited marker | ui.rs:1488 | `[edited]` | `tui-ui.rs:821` ` [edited]` | Faint |
| C090 | Mention marker | ui.rs:1491 | `[mention]` | `tui-ui.rs:824` ` [mention]` | Yellow |
| C091 | Reply action | ui.rs:1502 | `[reply]` | TUI `/reply <id> [text]` at `tui-app.rs:1566`, CLI `ovvc reply` at `cli-main.rs:189` | Hover and context menu |
| C092 | Author identity tooltip | ui.rs:1486 | `identity {author}` | None | Tooltip |
| C093 | Deleted reply preview | ui.rs:1519 | `deleted message` | `tui-ui.rs:661` same string | Fallback |
| C094 | Reply context | ui.rs:1522 | `\| re <{name}>: {preview}` | `tui-ui.rs:664` `  \| re <{target_name}>: {snippet}` | Muted |
| C095 | Deleted message | ui.rs:1531 | `[message deleted]` | `tui-ui.rs:741` `  [message deleted]` | Italic faint |
| C096 | Attachment chip | ui.rs:1544 | `[file: {name}  {size}]` | `tui-ui.rs:684` `  [file: {}  {}]`, CLI `ovvc attach` at `cli-main.rs:288` | Cyan |
| C097 | Attachment tooltip | ui.rs:1555 | `fetch and open this file` | CLI `ovvc download` at `cli-main.rs:296` | Constant |
| C098 | Reaction chip | ui.rs:1575 | `[{emoji} {n}]` | TUI `/react <id> <emoji>` at `tui-app.rs:1570`, no one-shot CLI reaction command | Cyan label |
| C099 | Reaction +1 | ui.rs:1619 | `+1` | `tui-ui.rs:1515` | Shortcode |
| C100 | Reaction joy | ui.rs:1620 | `:joy:` | `tui-ui.rs:1517` | Shortcode |
| C101 | Reaction tada | ui.rs:1621 | `:tada:` | `tui-ui.rs:1518` | Shortcode |
| C102 | Reaction heart | ui.rs:3451 | `<3` | `tui-ui.rs:1519` | Shortcode |
| C103 | Edit action | ui.rs:1637 | `[edit]` | TUI `/edit <id> <text>` at `tui-app.rs:1568`, CLI `ovvc edit` at `cli-main.rs:197` | Own messages |
| C104 | Delete action | ui.rs:1644 | `[delete]` | TUI `/delete <id>` at `tui-app.rs:1569`, CLI `ovvc delete` at `cli-main.rs:205` | Own messages |
| C105 | Avatar tooltip | ui.rs:1718 | `{author} [{presence}]` | None | Tooltip |

## 6. Composer

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C106 | One person typing | ui.rs:1841 | `-- {name} is typing` | `tui-ui.rs:1039` | Muted |
| C107 | Two people typing | ui.rs:1842 | `-- {name} and {name} are typing` | `tui-ui.rs:1040` | Muted |
| C108 | Many typing | ui.rs:1843 | `-- {n} others are typing` | `tui-ui.rs:1041` | Muted |
| C109 | Reply line | ui.rs:1852 | `\| re <{name}>: {preview}` | `tui-ui.rs:1055` `\| re <{}>: {preview}  (esc: cancel)` | Muted |
| C110 | Edit line | ui.rs:1867 | `\| edit: {preview}` | None | Yellow |
| C111 | Clear reply or edit | ui.rs:1859 and 1871 | `[x]` | TUI `/cancel` at `tui-app.rs:1580` | Button |
| C112 | Sending attachments | ui.rs:1886 | `-- sending {n} attachment{s} --` | None | Busy state |
| C113 | Staged file | ui.rs:1905 | `[file: {name}  {size}]` | TUI `/attach <file> [cap]` at `tui-app.rs:1574` | Cyan |
| C114 | Attach button | ui.rs:1929 | `[ attach ]` | TUI `/attach`, CLI `ovvc attach` | Toggle |
| C115 | Attach tooltip | ui.rs:1935 | `read a file and send it with the next message` | None | Constant |
| C116 | Attach path placeholder | ui.rs:1946 | `/path/to/file` | None | Placeholder |
| C117 | Add attachment | ui.rs:1951 | `[ add ]` | None | Button |
| C118 | Composer prompt | ui.rs:1968 | `>` | `tui-ui.rs:1304` `  > ` | Accent |
| C119 | Message placeholder | ui.rs:1974 | `message` | `tui-ui.rs:1074` `message` | Placeholder |
| C120 | Paste notice | ui.rs:1994 | `pasted {lines} lines; enter sends the whole block, shift+enter adds a line` | None | Notice |
| C121 | Send button | ui.rs:2001 | `[ send ]` | TUI Enter sends, CLI `ovvc send` at `cli-main.rs:181` | Primary |
| C122 | Composer helper | ui.rs:2007 | `enter: send   shift+enter: newline` | `tui-ui.rs:1089` `enter: send   esc: clear   /help` | Faint |

## 7. Voice panel

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C123 | Leave call | ui.rs:1057 | `[ leave call ]` | TUI `/voice leave` at `tui-voice.rs:713`, CLI `ovvc voice leave` at `cli-main.rs:373` | Primary |
| C124 | Join call | ui.rs:1066 | `[ join call ]` | TUI `/voice join` at `tui-voice.rs:712`, CLI `ovvc voice join` at `cli-main.rs:368` | Primary |
| C125 | Mute flag | ui.rs:1088 | `[ mute: on ]` and `[ mute: off ]` | TUI `/voice mute` and `/voice unmute` at `tui-voice.rs:714`, CLI `ovvc voice mute` at `cli-main.rs:378` | Bracket flag |
| C126 | Deafen flag | ui.rs:1091 | `[ deafen: on ]` and `[ deafen: off ]` | TUI `/voice deafen` and `/voice undeafen` at `tui-voice.rs:715`, CLI `ovvc voice deafen` at `cli-main.rs:386` | Bracket flag |
| C127 | PTT flag | ui.rs:1094 | `[ ptt: on ]` and `[ ptt: off ]` | TUI `/voice ptt on` and `/voice ptt off` at `tui-voice.rs:716`, CLI `ovvc voice ptt` at `cli-main.rs:394` | Bracket flag |
| C128 | Voice channel label | ui.rs:1098 | `#{channel_name}` | `tui-voice.rs:247` `VOICE #{channel_name}` | Faint |
| C129 | Not joined hint | ui.rs:1107 | `not in this call; the flags above are remembered and published when you join` | `tui-voice.rs:344` `voice: not in a call; select a voice channel and /voice join` | Faint |
| C130 | PTT hint | ui.rs:1114 | `push-to-talk is on: hold F8 to transmit` | `tui-voice.rs:716` mentions hold F8 | Faint |
| C131 | No call | ui.rs:1123 | `-- no call in progress --` | `tui-voice.rs:342` `voice: nobody is in this channel` | Muted |
| C132 | Capacity and election | ui.rs:1141 | `{capacity}  {topology}  master {master}  backup {backup}` | `tui-voice.rs:676` similar | Capacity is `{n}/6` |
| C133 | Topology label | ui.rs:1249 | `mesh` | `tui-voice.rs:212` `mesh` | Until the star hub exists |
| C134 | Audio counters | ui.rs:1151 | `audio: backend={}  peers={}  latency={}ms  xruns={}` | `tui-voice.rs:278` similar | Faint |
| C135 | Audio waiting | ui.rs:1154 | `audio: waiting for the daemon's audio service` | None | Faint |
| C136 | WebRTC direct link | ui.rs:1259 | `link: webrtc  rtt={}ms  lost={}  direct` | `tui-voice.rs:313` similar | Green |
| C137 | WebRTC relayed link | ui.rs:1257 | `link: webrtc  rtt={}ms  lost={}  relayed` | `tui-voice.rs:313` similar | Yellow |
| C138 | Fallback link | ui.rs:1265 | `link: {transport}  rtt=-  lost=-  relay=unknown` | `tui-voice.rs:319` same format | Muted |
| C139 | E2EE active | ui.rs:1276 | `e2ee: active  epoch={}` | `tui-voice.rs:291` `E2EE e{epoch}` | Green |
| C140 | E2EE no key | ui.rs:1278 | `! e2ee: no media key for this call; media is not flowing  epoch=0` | `tui-voice.rs:293` `E2EE none [no media]` | Red |
| C141 | E2EE peer key missing | ui.rs:1281 | `! e2ee: a peer has no usable media key; some media is dropped  epoch={}` | None | Red |
| C142 | E2EE dropped frames | ui.rs:1293 | `! e2ee: {n} media frame(s) dropped for a missing key, wrong epoch, replay or failed tag` | `tui-voice.rs:296` `errs={n}` | Red |
| C143 | Media error | ui.rs:1188 | `! media: {error}` | None | Red |
| C144 | Voice members header | ui.rs:1196 | `members` | `tui-voice.rs` roster | Section header |
| C145 | Speaking marker | ui.rs:1302 | `[spk]` | `tui-voice.rs:161` | Marker |
| C146 | Mute marker | ui.rs:1305 | `[mute]` | `tui-voice.rs:164` | Marker |
| C147 | Deafen marker | ui.rs:1308 | `[deaf]` | `tui-voice.rs:167` | Marker |
| C148 | PTT marker | ui.rs:1311 | `[ptt]` | `tui-voice.rs:170` | Marker |
| C149 | Master marker | ui.rs:1203 | `[master]` | `tui-voice.rs:225` | Yellow |
| C150 | Backup marker | ui.rs:1205 | `[backup]` | TUI has master and backup in roster | Marker |

## 8. Dialogs

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C151 | Dialog title, create commune | ui.rs:2119 | `create commune` | TUI `/new <name>` at `tui-app.rs:1537` | Window title wraps in `-- ... --` |
| C152 | Dialog title, create channel | ui.rs:2120 | `create channel` | TUI `/newchannel` | Window title |
| C153 | Dialog title, create category | ui.rs:2121 | `create category` | TUI `/newcategory` | Window title |
| C154 | Dialog title, channel settings | ui.rs:2122 | `channel settings` | TUI `/renamechannel`, `/movechannel` | Window title |
| C155 | Dialog title, join commune | ui.rs:2123 | `join commune` | TUI `/join` | Window title |
| C156 | Dialog title, invite | ui.rs:2124 | `invite` | TUI `/invite` | Window title |
| C157 | Dialog title, config | ui.rs:2125 | `config` | TUI `/config` at `tui-app.rs:1578` | Window title |
| C158 | Dialog title, profile | ui.rs:2126 | `profile` | TUI `/profile` | Window title |
| C159 | Window title format | ui.rs:2130 | `-- {title} --` | `tui-ui.rs:1343` `-- {} --` | Constant |
| C160 | Commune name label | ui.rs:2142 | `commune name` | TUI `/new` prompt | Label |
| C161 | Channel name label | ui.rs:2157 | `channel name` | TUI `/newchannel` | Label |
| C162 | Category name label | ui.rs:2193 | `category name` | TUI `/newcategory` | Label |
| C163 | Create button | ui.rs:2146 | `[ create ]` | None | Primary |
| C164 | Forum create note | ui.rs:2185 | `forum channels exist in the tree but have no thread UI yet` | `tui-ui.rs:599-604` similar | Faint |
| C165 | No channel selected | ui.rs:2211 | `no channel selected` | None | Faint |
| C166 | Channel gone | ui.rs:2215 | `that channel no longer exists` | None | Faint |
| C167 | Channel identity | ui.rs:2229 | `identity {id}` | None | Faint |
| C168 | Rename label | ui.rs:2234 | `name` | TUI `/renamechannel <channel> <name>` | Label |
| C169 | Mute channel | ui.rs:2246 | `[ mute channel ]` | TUI `/mute [channel\|guild]` at `tui-app.rs:1549` | Button |
| C170 | Unmute channel | ui.rs:2244 | `[ unmute channel ]` | TUI `/unmute [channel\|guild]` at `tui-app.rs:1550` | Button |
| C171 | Apply button | ui.rs:2259 | `[ apply ]` | None | Primary |
| C172 | Close button | ui.rs:2279 | `[ close ]` | None | Button |
| C173 | Channel delete note | ui.rs:2284 | `deleting a channel is not implemented; the log is append-only` | None | Faint |
| C174 | Invite code label | ui.rs:2290 | `paste an invite code` | TUI `/join <code>` prompt | Label |
| C175 | Join dialog button | ui.rs:2297 | `[ join ]` | TUI `/join <code>` at `tui-app.rs:1536` | Primary |
| C176 | Invite explanation | ui.rs:2308 | `an invite contains your current peer addresses, create one, then send it out of band` | TUI `/invite` at `tui-app.rs:1535` | Muted |
| C177 | Invite no address warning | ui.rs:2319 | `no dialable address yet, so an invite would be dead on arrival: go online from settings > network first` | None | Yellow |
| C178 | Create invite | ui.rs:2325 | `[ create invite ]` | TUI `/invite` | Primary |
| C179 | Copy invite | ui.rs:2339 | `[ copy ]` | None | Button |
| C180 | Create another invite | ui.rs:2342 | `[ create another ]` | None | Button |
| C181 | Kind label | ui.rs:2372 | `kind` | TUI `/newchannel [kind]` | Label |
| C182 | Kind button | ui.rs:2380 | `[{glyph} {label}]` | TUI kind argument | Text, announcement, voice, forum |
| C183 | Category label | ui.rs:2407 | `category` | TUI `in <category>` | Label |
| C184 | Category root | ui.rs:2412 | `root` | TUI `/movechannel <channel> <category\|root>` | Option |
| C185 | Category selected | ui.rs:2409 | `-- {current} --` | None | Combo text |

## 9. Profile window

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C186 | No profile | ui.rs:2487 | `no profile selected` | None | Faint |
| C187 | Self name | ui.rs:2504 | `{name} (you)` | `tui-ui.rs:442` | Accent |
| C188 | Profile id | ui.rs:2513 | `id {short_id}` | TUI `/whoami`, CLI `ovvc id` at `cli-main.rs:167` | Faint |
| C189 | Joined | ui.rs:2523 | `joined {date}` | None | Muted |
| C190 | Message count | ui.rs:2528 | `messages {n}` | None | Muted |
| C191 | Last activity | ui.rs:2535 | `last activity {date} {time}` | None | Muted |
| C192 | Last activity never | ui.rs:2544 | `last activity never` | None | Faint |
| C193 | Profile unpublished | ui.rs:2552 | `this profile has never been published` | None | Faint |
| C194 | Loading profile | ui.rs:2561 | `-- loading profile --` | None | Loading |
| C195 | Profile unavailable | ui.rs:2569 | `-- profile unavailable --` | None | Yellow |
| C196 | Retry | ui.rs:2573 | `[ retry ]` | None | Button |
| C197 | About label | ui.rs:2582 | `about` | TUI `/about <text>` at `tui-app.rs:1557`, CLI `ovvc profile --about` | Label |
| C198 | About hint | ui.rs:2588 | `a short introduction` | None | Placeholder |
| C199 | Pronouns label | ui.rs:2592 | `pronouns` | TUI `/pronouns <text>` at `tui-app.rs:1559` | Label |
| C200 | Pronouns hint | ui.rs:2597 | `they/them` | None | Placeholder |
| C201 | Links label | ui.rs:2602 | `links (one http(s) link per line)` | TUI `/links <url> [<url>...]` at `tui-app.rs:1560` | Label |
| C202 | Link hint | ui.rs:2611 | `https://example.com` | None | Placeholder |
| C203 | Profile limits | ui.rs:2615 | `about {n} / {MAX_PROFILE_ABOUT_BYTES} bytes, up to {MAX_PROFILE_LINKS} links of {MAX_PROFILE_LINK_BYTES} bytes` | None | Faint |
| C204 | Saving | ui.rs:2627 | `[ saving... ]` | None | Disabled |
| C205 | Save | ui.rs:2630 | `[ save ]` | CLI `ovvc profile` | Primary |
| C206 | Cancel | ui.rs:2643 | `[ cancel ]` | None | Button |
| C207 | No about | ui.rs:2653 | `(no about)` | None | Faint |
| C208 | Pronouns none | ui.rs:2669 | `(none)` | None | Faint |
| C209 | Links section | ui.rs:2677 | `links` | None | Section header |
| C210 | Links none | ui.rs:2679 | `(none)` | None | Faint |
| C211 | Edit profile | ui.rs:2699 | `[ edit profile ]` | None | Button |
| C212 | Opening DM | ui.rs:2713 | `[ opening... ]` | None | Disabled |
| C213 | Message member | ui.rs:2715 | `[ message ]` | TUI `/dm [member]` at `tui-app.rs:1562`, CLI `ovvc dm` at `cli-main.rs:233` | Button |
| C214 | Close profile | ui.rs:2736 | `[ close ]` | None | Button |

## 10. Settings window

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C215 | Settings tab profile | state.rs:413 | `profile` | TUI `/settings` at `tui-app.rs:1553` | Tab |
| C216 | Settings tab notifications | state.rs:414 | `notifications` | TUI `/settings` | Tab |
| C217 | Settings tab appearance | state.rs:415 | `appearance` | TUI `/settings` | Tab |
| C218 | Settings tab policy | state.rs:416 | `policy` | TUI `/policy` at `tui-app.rs:1554` | Tab |
| C219 | Settings tab network | state.rs:417 | `network` | TUI `/status` at `tui-app.rs:1579` | Tab |
| C220 | Settings tab about | state.rs:418 | `about` | TUI `/config` | Tab |
| C221 | Settings tab button | ui.rs:2844 | `[{label}]` | None | Tab label |
| C222 | Display name label | ui.rs:2863 | `display name` | TUI `/name <name>` at `tui-app.rs:1577` | Label |
| C223 | Save name | ui.rs:2865 | `[ save name ]` | None | Primary |
| C224 | Display name note | ui.rs:2877 | `the display name is per commune and is signed into the log` | None | Faint |
| C225 | Presence label | ui.rs:2882 | `presence` | TUI `/presence <status>` | Label |
| C226 | Presence option | ui.rs:2896 | `{marker} {label}` | TUI `/presence <status>` | Button |
| C227 | Identity | ui.rs:2908 | `identity {identity}` | TUI `/whoami` | Faint |
| C228 | Public key | ui.rs:2915 | `public key {key}` | None | Faint |
| C229 | Desktop notifications | ui.rs:2925 | `desktop notifications` | TUI `/desktop <on\|off>` at `tui-app.rs:1547` | Checkbox |
| C230 | Do not disturb | ui.rs:2934 | `do not disturb` | TUI `/dnd <on\|off>` at `tui-app.rs:1546` | Checkbox |
| C231 | DND note | ui.rs:2941 | `dnd and quiet hours suppress in-app alerts as well as desktop popups` | None | Faint |
| C232 | Quiet hours label | ui.rs:2948 | `quiet hours (UTC, HH:MM)` | TUI `/quiet <from> <to>` at `tui-app.rs:1548` | Label |
| C233 | Quiet hours to | ui.rs:2959 | `to` | None | Label |
| C234 | Quiet start hint | ui.rs:2957 | `22:00` | None | Placeholder |
| C235 | Quiet end hint | ui.rs:2964 | `07:00` | None | Placeholder |
| C236 | Quiet hours note | ui.rs:2973 | `the daemon has no timezone database, so this window is UTC` | None | Faint |
| C237 | Mute commune | ui.rs:2984 | `[ mute this commune ]` | TUI `/mute guild` | Button |
| C238 | Unmute commune | ui.rs:2982 | `[ unmute this commune ]` | TUI `/unmute guild` | Button |
| C239 | Muted channels header | ui.rs:2995 | `muted channels` | None | Section header |
| C240 | Unmute channel | ui.rs:3004 | `[ unmute ]` | TUI `/unmute channel` | Button |
| C241 | Member panel checkbox | ui.rs:3017 | `member panel` | TUI `/members` at `tui-app.rs:1576` | Checkbox |
| C242 | Theme section | ui.rs:3020 | `theme` | TUI `/theme` at `tui-app.rs:1580` maybe `/config` | Section header |
| C243 | Appearance note | ui.rs:3024 | `one monospace face, reverse-video selection, brackets over glyphs` | None | Faint |
| C244 | Policy section | ui.rs:3030 | `policy` | TUI `/policy` | Section header |
| C245 | Policy not loaded | ui.rs:3034 | `not loaded yet; select a commune and reopen this panel` | None | Faint |
| C246 | Policy guild line | ui.rs:3042 | `guild    {profile} / {topology}` | `tui-app.rs` policy output | Text |
| C247 | Policy client floor set | ui.rs:3052 | `set (see axes)` | None | Text |
| C248 | Policy client floor none | ui.rs:3050 | `none` | None | Text |
| C249 | Policy client line | ui.rs:3055 | `client   floor {floor}` | None | Text |
| C250 | Policy table header | ui.rs:3063 | `axis`, `guild`, `client floor`, `effective`, `raised` | None | Text |
| C251 | Policy axes | ui.rs:2762-2829 | `discovery`, `transport`, `padding`, `author_identity`, `timestamps`, `hardware_keys`, `plugins` | None | Read model |
| C252 | Raised by client | ui.rs:3090 | `raised by client: {raised}` | None | Text |
| C253 | Policy read model note | ui.rs:3096 | `read model only; policy enforcement, signed policy events and media keys are not implemented` | None | Yellow |
| C254 | Daemon line | ui.rs:3107 | `daemon {version}` | TUI `/config`, CLI `ovvc doctor` at `cli-main.rs:161` | Text |
| C255 | Data directory | ui.rs:3115 | `data {path}` | CLI `ovvc path` at `cli-main.rs:335` | Faint |
| C256 | Listen section | ui.rs:3122 | `listen` | CLI `ovvc chat --listen` at `cli-main.rs:315` | Section header |
| C257 | Dial section | ui.rs:3128 | `dial` | CLI `ovvc chat --dial` at `cli-main.rs:318` | Section header |
| C258 | Dial hint | ui.rs:3131 | `optional, for a peer that cannot be discovered` | None | Placeholder |
| C259 | Address note | ui.rs:3137 | `space separated addresses; /ip4/0.0.0.0/tcp/0 lets the OS pick a port, and peers on the same LAN also find each other over mDNS` | None | Faint |
| C260 | No commune online warning | ui.rs:3145 | `create or join a commune before going online` | None | Yellow |
| C261 | Go offline | ui.rs:3152 | `[ go offline ]` | TUI `/disconnect` at `tui-app.rs:1534` | Button |
| C262 | Go online | ui.rs:3158 | `[ go online ]` | TUI `/connect` at `tui-app.rs:1533` | Button |
| C263 | Listen addresses | ui.rs:3164 | `listen addresses` | CLI `ovvc chat` output | Section header |
| C264 | None yet | ui.rs:3166 and 3173 | `(none yet)` | None | Faint |
| C265 | Peers section | ui.rs:3171 | `peers` | None | Section header |
| C266 | Peer row | ui.rs:3178 | `{marker} {peer}` | None | Text |
| C267 | Relay note | ui.rs:3194 | `relay-only mode and hiding your IP are not implemented; peers dial the addresses above` | None | Yellow |
| C268 | Refresh | ui.rs:3200 | `[ refresh ]` | None | Button |
| C269 | Shutdown daemon | ui.rs:3203 | `[ shutdown daemon ]` | Tray `Quit daemon` | Button |
| C270 | About title | ui.rs:3210 | `ovvc // a terminal for peers` | TUI onboarding at `tui-ui.rs:1107-1110` | Text |
| C271 | About transport | ui.rs:3224 | `signed append-only log, per-commune lamport clocks, libp2p transport` | None | Faint |
| C272 | About placeholders | ui.rs:3232 | `forums, media playback and moderation have no backing yet; the UI shows them as placeholders` | None | Faint |

## 11. First-run wizard

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C273 | Wizard title | ui.rs:3251 | `-- getting started --` | TUI onboarding at `tui-ui.rs:1107-1263` | Window title |
| C274 | Wizard brand | ui.rs:3259 | `ovvc` | `tui-ui.rs:1107` `  ovvc` | Accent |
| C275 | Wizard tagline | ui.rs:3261 | `a terminal for peers` | `tui-ui.rs:1110` `  a terminal for peers` | Faint |
| C276 | Wizard ownership | ui.rs:3268 | `you hold your own identity, and every commune you join keeps a signed log on your machine` | `tui-ui.rs` onboarding | Text |
| C277 | Wizard explanation | ui.rs:3275 | `this window sets up a display name and walks through the privacy options before you create or join a commune; the options that have no backing say so` | `tui-ui.rs` onboarding | Muted |
| C278 | Wizard theme section | ui.rs:3281 | `theme` | None | Section header |
| C279 | Wizard begin | ui.rs:3285 | `[ begin ]` | `tui-ui.rs:1124` `  enter: continue` | Primary |
| C280 | Wizard skip | ui.rs:3288 | `[ skip ]` | `tui-ui.rs:1189` `skip for now` | Button |
| C281 | Wizard profile section | ui.rs:3294 | `profile` | None | Section header |
| C282 | Wizard display name | ui.rs:3295 | `display name` | `tui-ui.rs:1117` `What should people call you?` | Label |
| C283 | Wizard name note | ui.rs:3301 | `the name is stored per commune, signed into the log, and shown instead of your key` | `tui-ui.rs:1124` similar | Faint |
| C284 | Wizard identity | ui.rs:3310 | `your identity: {id}` | None | Faint |
| C285 | Wizard back | ui.rs:3319 | `[ back ]` | `tui-ui.rs` esc: back | Button |
| C286 | Wizard next | ui.rs:3322 | `[ next ]` | `tui-ui.rs` enter: continue | Primary |
| C287 | Wizard privacy section | ui.rs:3328 | `privacy and security` | `tui-ui.rs:1130` `  Privacy and security` | Section header |
| C288 | Hide IP | ui.rs:3329 | `hide my IP from peers` | `tui-ui.rs:1143` same string | Checkbox |
| C289 | Hide IP note | ui.rs:3332 | `no backing yet: the daemon advertises and dials direct addresses` | `tui-ui.rs:1146` similar | Yellow |
| C290 | Relay only | ui.rs:3337 | `relay only` | `tui-ui.rs:1158` same string | Checkbox |
| C291 | Relay note | ui.rs:3340 | `no relay service exists yet and this choice is not saved past this window; the daemon always dials direct` | `tui-ui.rs:1161` similar | Yellow |
| C292 | Presence visibility | ui.rs:3347 | `let commune members see my presence` | None | Checkbox |
| C293 | Presence note | ui.rs:3351 | `not saved yet: presence is shown to commune members regardless of this box` | None | Faint |
| C294 | Telemetry | ui.rs:3358 | `send anonymous usage data` | `tui-ui.rs:1166` says telemetry none | Checkbox |
| C295 | Telemetry note | ui.rs:3361 | `ovvc collects no telemetry; this toggle is a placeholder` | `tui-ui.rs:1166` | Faint |
| C296 | Block list note | ui.rs:3367 | `block list: not implemented yet, no one can be blocked from here` | `tui-ui.rs:1166` similar | Faint |
| C297 | Invite policy note | ui.rs:3373 | `invite policy: invites are bearer codes, so anyone holding one can join` | `tui-ui.rs:1170` similar | Faint |
| C298 | Wizard ready section | ui.rs:3389 | `ready` | `tui-ui.rs:1181` `How do you want to start?` | Section header |
| C299 | Wizard no name | ui.rs:3393 | `no display name set` | None | Text |
| C300 | Wizard name summary | ui.rs:3395 | `display name: {name}` | None | Text |
| C301 | Wizard name note | ui.rs:3402 | `the name is applied to the first commune you open; you can change it per commune later` | None | Faint |
| C302 | Wizard create commune | ui.rs:3409 | `[ create commune ]` | `tui-ui.rs:1187` `create commune` | Primary |
| C303 | Wizard join invite | ui.rs:3414 | `[ join with an invite ]` | `tui-ui.rs:1188` `join commune` | Button |
| C304 | Wizard finish | ui.rs:3419 | `[ finish ]` | `tui-ui.rs:1189` `skip for now` | Button |

## 12. Tray and theme

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C305 | Tray open | tray.rs:139 | `Open ovvc GUI` | None | Menu item |
| C306 | Tray status | tray.rs:39-45 | `{n} peer(s)  \|  ovvc-daemon {version}` | None | Disabled line |
| C307 | Tray quit | tray.rs:153 | `Quit daemon` | None | Menu item |
| C308 | Tray title | tray.rs:117 | `ovvc-daemon {version}` | None | Window title |
| C309 | Theme description Phosphor | theme-lib.rs:159 | `Green phosphor on black, the original palette` | TUI `/theme` at `cli-main.rs:281` | Tooltip |
| C310 | Theme description Amber | theme-lib.rs:160 | `Amber and cream on near-black, a warm CRT terminal` | TUI `/theme` | Tooltip |
| C311 | Theme description Ice | theme-lib.rs:161 | `Cool cyan and blue on near-black` | TUI `/theme` | Tooltip |
| C312 | Theme description Paper | theme-lib.rs:162 | `Dark ink on warm paper, a light terminal` | TUI `/theme` | Tooltip |
| C313 | Theme button | ui.rs:2418 | `[ {label} ]` | CLI `ovvc theme <preset>` | Four presets |
| C314 | Theme saved | ui.rs:2439 | `saved to {path}` | None | Faint |
| C315 | Theme built-in fallback | ui.rs:2443 | `the built-in palette` | None | Faint |
| C316 | Theme save error | ui.rs:2452 | `could not save the theme: {error}` | None | Error |

## 13. Notices, errors and state strings

| ID | Element | Source | Current text | TUI or CLI equivalent | Notes |
| --- | --- | --- | --- | --- | --- |
| C317 | Attach success | state.rs:1152 | `attached {name} ({size})` | TUI `/attach` status | Notice |
| C318 | Attach failure | state.rs:1166 | `could not attach {path}: {error}` | None | Error |
| C319 | Save success | state.rs:1171 | `saved {name} to {path}` | CLI `ovvc download` | Notice |
| C320 | Save but no open | state.rs:1174 | `saved {path}, but could not open it: {error}` | None | Error |
| C321 | Fetch failure | state.rs:1179 | `could not fetch {name}: {error}` | CLI `ovvc download` | Error |
| C322 | Join named missing commune | state.rs:1449 | `the invite named a commune the daemon could not load` | None | Error |
| C323 | Connecting notice | state.rs:1483 | `connecting: waiting for the daemon to report a listen address` | TUI status `connecting` at `tui-ui.rs:946` | Notice |
| C324 | Offline notice | state.rs:1490 | `offline` | TUI status `offline` | Notice |
| C325 | Profile saved | state.rs:1517 | `profile saved` | None | Notice |
| C326 | DM notice | state.rs:1546 | `dm with {name}` | None | Notice |
| C327 | Mention notice | state.rs:2003 | `mentioned you` | None | Notice fragment |
| C328 | Reply notice | state.rs:2004 | `replied to you` | None | Notice fragment |
| C329 | Notification notice | state.rs:2013 | `{who} {what} in #{channel}: {excerpt}` | None | Notice |
| C330 | Fetching notice | app.rs:993 | `fetching {name}...` | None | Notice |
| C331 | Connect timeout | app.rs:536 | `the daemon did not report a listen address within ten seconds` | None | Error |
| C332 | Invite no address | app.rs:1269 | `no dialable address yet: take the commune online before creating an invite` | None | Error |
| C333 | Address problem | state.rs:2480 | `{token} is not a multiaddress, write it like /ip4/0.0.0.0/tcp/41000 or leave the field empty` | CLI address parsing | Error |
| C334 | Profile no draft | state.rs:1007 | `no profile is open` | None | Validation |
| C335 | About too long | state.rs:1013 | `about is {n} bytes, over the {limit} limit` | None | Validation |
| C336 | Pronouns too long | state.rs:1019 | `pronouns are {n} bytes, over the {limit} limit` | None | Validation |
| C337 | Link not http | state.rs:1027 | `{link} is not an http(s) link` | None | Validation |
| C338 | Link too long | state.rs:1031 | `one link is {n} bytes, over the {limit} limit` | None | Validation |
| C339 | Too many links | state.rs:1039 | `{n} links, the limit is {limit}` | None | Validation |
| C340 | Time format fallback | ui.rs:3462 | `--:--` | `tui-ui.rs:1528` | Fallback |
| C341 | Date format fallback | ui.rs:3476 | `---- -- --` | `tui-ui.rs:1541` | Fallback |

## 14. TUI and CLI equivalents for the same actions

This is not a full CLI reference. It records where the same action is described in the terminal frontend or the CLI, so the later copy pass can keep the frontends consistent.

| Action | GUI string or control | TUI | CLI |
| --- | --- | --- | --- |
| Send message | `[ send ]` and `enter: send` | Enter sends, `tui-ui.rs:1089` | `ovvc send` at `cli-main.rs:181` |
| Reply | `[reply]` and `\| re <...>` | `/reply <id> [text]` at `tui-app.rs:1566` | `ovvc reply` at `cli-main.rs:189` |
| Edit | `[edit]` | `/edit <id> <text>` at `tui-app.rs:1568` | `ovvc edit` at `cli-main.rs:197` |
| Delete | `[delete]` | `/delete <id>` at `tui-app.rs:1569` | `ovvc delete` at `cli-main.rs:205` |
| React | `[+1]`, `[:joy:]`, `[:tada:]`, context menu | `/react <id> <emoji>` at `tui-app.rs:1570` | No one-shot reaction command in the current CLI surface |
| Create commune | `[ create commune ]`, `create commune` | `/new <name>` at `tui-app.rs:1537` | `ovvc guild create` at `cli-main.rs:411` |
| Join commune | `[ join ]`, `join commune` | `/join <code>` at `tui-app.rs:1536` | `ovvc guild join` at `cli-main.rs:427` |
| Invite | `[ create invite ]` | `/invite` at `tui-app.rs:1535` | `ovvc guild invite` at `cli-main.rs:417` |
| Create channel | `[ create ]` in create channel | `/newchannel [kind] <name> [in <category>]` at `tui-app.rs:1538` | `ovvc channel create` at `cli-main.rs:433` |
| Create category | `[ create ]` in create category | `/newcategory <name>` at `tui-app.rs:1540` | No one-shot category command in the current CLI surface |
| Rename channel | `[ apply ]` in channel settings | `/renamechannel <channel> <name>` at `tui-app.rs:1541` | No one-shot rename command in the current CLI surface |
| Move channel | `[ apply ]` in channel settings | `/movechannel <channel> <category\|root>` at `tui-app.rs:1542` | No one-shot move command in the current CLI surface |
| Search | `find:` and search results | `/search <text>` at `tui-app.rs:1543`, `/open <n>` at `tui-app.rs:1544` | `ovvc search` at `cli-main.rs:246` |
| Presence | presence menu and settings | `/presence <status>` at `tui-app.rs:1545` | `ovvc presence` at `cli-main.rs:255` |
| Do not disturb | `do not disturb` checkbox | `/dnd <on\|off>` at `tui-app.rs:1546` | No one-shot CLI flag |
| Desktop notifications | `desktop notifications` checkbox | `/desktop <on\|off>` at `tui-app.rs:1547` | No one-shot CLI flag |
| Quiet hours | `quiet hours (UTC, HH:MM)` | `/quiet <from> <to>` and `/quiet off` at `tui-app.rs:1548` | No one-shot CLI flag |
| Mute channel or commune | `[ mute channel ]`, `[ mute this commune ]` | `/mute [channel\|guild]` at `tui-app.rs:1549` | No one-shot CLI flag |
| Unmute channel or commune | `[ unmute ]`, `[ unmute this commune ]` | `/unmute [channel\|guild]` at `tui-app.rs:1550` | No one-shot CLI flag |
| Voice join | `[ join call ]` | `/voice join` at `tui-voice.rs:712` | `ovvc voice join` at `cli-main.rs:368` |
| Voice leave | `[ leave call ]` | `/voice leave` at `tui-voice.rs:713` | `ovvc voice leave` at `cli-main.rs:373` |
| Voice mute | `[ mute: on/off ]` | `/voice mute` and `/voice unmute` at `tui-voice.rs:714` | `ovvc voice mute` at `cli-main.rs:378` |
| Voice deafen | `[ deafen: on/off ]` | `/voice deafen` and `/voice undeafen` at `tui-voice.rs:715` | `ovvc voice deafen` at `cli-main.rs:386` |
| Push to talk | `[ ptt: on/off ]` and hold F8 | `/voice ptt on` and `/voice ptt off` at `tui-voice.rs:716` | `ovvc voice ptt` at `cli-main.rs:394` |
| Voice status | voice panel counters | `/voice status` at `tui-voice.rs:717` | `ovvc voice status` at `cli-main.rs:402` |
| Profile | profile window | `/profile [member]` at `tui-app.rs:1556` | `ovvc member` at `cli-main.rs:211`, `ovvc profile` at `cli-main.rs:218` |
| About text | `about` field | `/about <text>` at `tui-app.rs:1557` | `ovvc profile --about` |
| Pronouns | `pronouns` field | `/pronouns <text>` at `tui-app.rs:1559` | `ovvc profile --pronouns` |
| Links | `links` field | `/links <url> [<url>...]` at `tui-app.rs:1560` | `ovvc profile --link` at `cli-main.rs:227` |
| Direct message | `[ message ]`, DM row | `/dm [member]` at `tui-app.rs:1562` | `ovvc dm` at `cli-main.rs:233` |
| Switch commune | guild tab | `/guild\|/commune <n\|name>` at `tui-app.rs:1564` | `--guild` arguments on commands |
| Switch channel | channel row | `/channel <name>` at `tui-app.rs:1565` | `--channel` arguments on commands |
| History | `[ load older ]` | `/history` at `tui-app.rs:1573` | `ovvc history` at `cli-main.rs:239` |
| Attach | `[ attach ]` | `/attach <file> [cap]` at `tui-app.rs:1574` | `ovvc attach` at `cli-main.rs:288` |
| Members | `[members]` | `/members` at `tui-app.rs:1576` | `ovvc member list` context |
| Display name | `display name` field | `/name <name>` at `tui-app.rs:1577` | `ovvc profile --name` at `cli-main.rs:218` |
| Config | `[config]` | `/config` at `tui-app.rs:1578` | `ovvc config show` at `cli-main.rs:338` |
| Network status | `net:online` and `net:offline` | `/status` at `tui-app.rs:1579` | `ovvc doctor` at `cli-main.rs:161` |
| Theme | theme picker | `/config` shows theme | `ovvc theme` at `cli-main.rs:281` |
| Online and offline | `[ go online ]`, `[ go offline ]` | `/connect` and `/disconnect` at `tui-app.rs:1533-1534` | `ovvc chat` at `cli-main.rs:309` |
| Quit | `[ shutdown daemon ]` | `/quit` at `tui-app.rs:1582` | Process signal or `ovvc` shutdown op |
| Identity | `identity {id}` | `/whoami` at `tui-app.rs:1581` | `ovvc id` at `cli-main.rs:167` |

## 15. Placeholders, extensions and Copy TBD

These are not current final copy. They are recorded so the user can decide what to keep, reword or remove.

| Item | Status | Source or reason |
| --- | --- | --- |
| Voice participant tile | Extension | The GUI renders roster rows with `[spk]`, `[mute]`, `[deaf]`, `[ptt]`, `[master]` and `[backup]`, not tiles. The Figma tile is a proposal for the star topology. |
| Call control bar | Extension | The GUI uses inline bracket flag buttons and `[ leave call ]`, not a bottom bar. The Figma bar is an arrangement proposal. |
| Danger button | Extension | The GUI uses the red token for alerts and destructive message actions, not a dedicated danger button. The Figma danger variant is a design-system extension. |
| Attachment viewer | Copy TBD | The GUI has file chips and fetches files to the OS. There is no in-app viewer screen. The screen in Figma is a presentation of the current chips and notices. |
| Error log and diagnostics screen | Copy TBD | The GUI has one alert strip, the error class and the daemon log path. There is no dedicated diagnostics screen. The Figma screen shows those pieces. |
| Security, policy and error sample messages | Copy TBD | The class labels are sourced. The sample message bodies are placeholders. |
| Search hit sample bodies | Copy TBD | The format is sourced. The sample message bodies are placeholder content. |
| Message bodies, names, guild names and file sizes in screens | Sample content | These are not product copy. Use the user's change list before treating them as final. |
| Invite code `ovvc1...` | Copy TBD | Placeholder for a real signed invite code. |
| Theme saved path `~/.config/ovvc/theme.toml` | Illustrative | The GUI prints the actual path from `theme::theme_path()`. |
| Daemon log path `/path/to/daemon.log` | Copy TBD | The GUI prints the real daemon log path in a bug alert. |

## 16. Source notes

- The default theme is Phosphor. The theme picker writes `preset = "..."` to `theme.toml` and discards explicit overrides, as documented in `theme-lib.rs:444-461`.
- The GUI requests Monospace for every text style. The egui default monospace face is Hack. See `tokens.json` for the exact type scale and provenance.
- The loading masks are `100000000`, `110000000`, `110100000`, `011011000`, `100100100`, `000000111`, `000001011`, `001001000` in row-major order. See `loading.rs:30-43` and `design/tokens.json`.
- The tray icon uses a hardcoded neon green `#39ff14`, not the Phosphor accent `#5cff8a`. See `tray.rs:36`.
- No string in this inventory was changed. Where the source has a format string, the placeholders are preserved.
