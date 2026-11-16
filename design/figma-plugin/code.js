// ovvc design source: build an editable Figma file from the current theme and GUI.
//
// This plugin is deliberately offline: no network access, no external images,
// no hard-coded final copy beyond strings already in the GUI source. Every
// visible string is a real text node. Every palette colour is a paint style and
// every type size is a text style. The loader and icons are drawn with shapes.
//
// Run it in a fresh blank Figma Design file. If any page whose name starts with
// "ovvc / " already exists, it stops rather than overwrite edits.

const COVER_PAGE = "ovvc / 00 Cover";
const PAGE_NAMES = [
  COVER_PAGE,
  "ovvc / 01 Tokens",
  "ovvc / 02 Components",
  "ovvc / 03 Screens",
  "ovvc / 04 Voice and topology",
  "ovvc / 05 Loading and motion",
  "ovvc / 06 Copy inventory and handoff"
];

const VERSION = "0.1.0";
const BUILD_DATE = "2026-11-16";

const TYPE = {
  heading: 16,
  body: 14.5,
  mono: 14,
  button: 13,
  small: 11.5,
  avatar: 40,
  micro: 10,
  status: 11,
  ui12: 12,
  ui13: 13,
  ui14: 14,
  brand15: 15,
  title22: 22,
  display26: 26
};

const PALETTES = {
  phosphor: {
    label: "Phosphor",
    description: "Green phosphor on black, the original palette",
    colors: {
      background: "#080c09", panel: "#0c110d", chat: "#090e0a", input: "#050906",
      hover: "#152419", border: "#223a28", accent: "#5cff8a", accent_dim: "#1c4d2d",
      text: "#b8d4bc", bright: "#e0ffe6", muted: "#748f7a", faint: "#4b6350",
      green: "#5cff8a", yellow: "#ffc257", red: "#ff6b6b", cyan: "#6ce6f2",
      magenta: "#d88be8", blue: "#7cb8ff", code: "#111c14",
      selection_background: "#5cff8a", selection_foreground: "#080c09"
    },
    authors: ["#5cff8a", "#6ce6f2", "#ffc257", "#d88be8", "#7cb8ff", "#b8d4bc"],
    loading: { resting: "#4b6350", trail: "#286e3e", head: "#5cff8a" }
  },
  amber: {
    label: "Amber",
    description: "Amber and cream on near-black, a warm CRT terminal",
    colors: {
      background: "#0a0806", panel: "#100d09", chat: "#0c0906", input: "#060504",
      hover: "#241a0e", border: "#3d2b14", accent: "#ffb000", accent_dim: "#4d3408",
      text: "#e8c88a", bright: "#ffe3b0", muted: "#9a7c4a", faint: "#7a6440",
      green: "#9ccc65", yellow: "#ffd166", red: "#ff6b5e", cyan: "#7fd4c1",
      magenta: "#e39ad6", blue: "#86adff", code: "#16100a",
      selection_background: "#ffb000", selection_foreground: "#0a0806"
    },
    authors: ["#ffb000", "#ffd166", "#e8c88a", "#9ccc65", "#7fd4c1", "#ff8f6b"],
    loading: { resting: "#7a6440", trail: "#906305", head: "#ffb000" }
  },
  ice: {
    label: "Ice",
    description: "Cool cyan and blue on near-black",
    colors: {
      background: "#05080d", panel: "#080d15", chat: "#060a11", input: "#03060b",
      hover: "#10202f", border: "#1e3a52", accent: "#4fd6ff", accent_dim: "#10384d",
      text: "#b8dcea", bright: "#e6f7ff", muted: "#6f93a6", faint: "#47677a",
      green: "#59e6a8", yellow: "#ffd166", red: "#ff6b7a", cyan: "#4fd6ff",
      magenta: "#b18cff", blue: "#6aa8ff", code: "#0b1622",
      selection_background: "#4fd6ff", selection_foreground: "#05080d"
    },
    authors: ["#4fd6ff", "#6aa8ff", "#59e6a8", "#b18cff", "#e6f7ff", "#ffd166"],
    loading: { resting: "#47677a", trail: "#266e8a", head: "#4fd6ff" }
  },
  paper: {
    label: "Paper",
    description: "Dark ink on warm paper, a light terminal",
    colors: {
      background: "#f4f0e4", panel: "#ebe6d8", chat: "#f0ecdf", input: "#faf8f0",
      hover: "#ddd6c2", border: "#b3a98f", accent: "#0b6b5a", accent_dim: "#b9d8cf",
      text: "#20261f", bright: "#000000", muted: "#55604f", faint: "#777c6b",
      green: "#196b32", yellow: "#7a5900", red: "#b3261e", cyan: "#006b7a",
      magenta: "#8a2f7a", blue: "#1a4f9c", code: "#e6e0d0",
      selection_background: "#b9d8cf", selection_foreground: "#08110d"
    },
    authors: ["#196b32", "#1a4f9c", "#7a5900", "#8a2f7a", "#006b7a", "#20261f"],
    loading: { resting: "#55604f", trail: "#505e56", head: "#0b6b5a" }
  }
};

const COLOR_FIELDS = [
  "background", "panel", "chat", "input", "hover", "border", "accent",
  "accent_dim", "text", "bright", "muted", "faint", "green", "yellow",
  "red", "cyan", "magenta", "blue", "code", "selection_background",
  "selection_foreground"
];

const C = PALETTES.phosphor.colors;
const LOADING = PALETTES.phosphor.loading;

const LOADING_STATES = [
  { active: [0], head: 0 },
  { active: [0, 1], head: 1 },
  { active: [0, 1, 3], head: 3 },
  { active: [1, 2, 4, 5], head: 5 },
  { active: [0, 3, 6], head: 6 },
  { active: [6, 7, 8], head: 8 },
  { active: [5, 7, 8], head: 5 },
  { active: [2, 5], head: 2 }
];

const CHANNEL_KINDS = {
  Text: { glyph: "#", label: "text" },
  Announcement: { glyph: "!", label: "announcement" },
  Voice: { glyph: "~", label: "voice" },
  Forum: { glyph: "?", label: "forum" }
};

const PRESENCE = {
  Online: { glyph: "*", label: "online", color: C.green },
  Away: { glyph: "~", label: "away", color: C.yellow },
  DoNotDisturb: { glyph: "!", label: "dnd", color: C.red },
  Offline: { glyph: "-", label: "offline", color: C.faint }
};

const TEXT_STYLES = [
  { name: "heading", size: 16, weight: "regular", color: C.text },
  { name: "body", size: 14.5, weight: "regular", color: C.text },
  { name: "body-strong", size: 14.5, weight: "bold", color: C.bright, tracking: 0.3 },
  { name: "monospace", size: 14, weight: "regular", color: C.text },
  { name: "button", size: 13, weight: "regular", color: C.text },
  { name: "small", size: 11.5, weight: "regular", color: C.muted },
  { name: "micro", size: 10, weight: "regular", color: C.faint },
  { name: "status", size: 11, weight: "regular", color: C.muted },
  { name: "ui-12", size: 12, weight: "regular", color: C.text },
  { name: "ui-13", size: 13, weight: "regular", color: C.text },
  { name: "ui-14", size: 14, weight: "regular", color: C.bright },
  { name: "brand-15", size: 15, weight: "bold", color: C.accent },
  { name: "title-22", size: 22, weight: "bold", color: C.accent },
  { name: "display-26", size: 26, weight: "bold", color: C.accent },
  { name: "section", size: 11, weight: "regular", color: C.muted }
];

const COPY_ROWS = [
  ["C001", "Top bar", "ui.rs:61", "ovvc"],
  ["C002", "Top bar", "ui.rs:62", "//"],
  ["C003", "Top bar", "ui.rs:70", "find:"],
  ["C004", "Top bar", "ui.rs:75", "..."],
  ["C005", "Top bar", "ui.rs:88", "[members]"],
  ["C006", "Top bar", "ui.rs:95", "[config]"],
  ["C007", "Top bar", "ui.rs:197", "The GUI is a thin client of ovvc-daemon"],
  ["C008", "Alerts", "ui.rs:120-125", "! bug / ! warning / ! security / ! policy / ! error"],
  ["C009", "Alerts", "ui.rs:133", "{message} (log: {path})"],
  ["C010", "Alerts", "ui.rs:148", "notice"],
  ["C011", "Alerts", "ui.rs:171", "[ dismiss ]"],
  ["C012", "Guild tabs", "ui.rs:242", "[+]  tooltip: Create a commune"],
  ["C013", "Guild tabs", "ui.rs:247-248", "[join]  tooltip: Join a commune with an invite"],
  ["C014", "Guild tabs", "ui.rs:266-268", "[{n}] {name} ({unread})"],
  ["C015", "Status bar", "ui.rs:310", "net:online / net:offline"],
  ["C016", "Status bar", "ui.rs:324-326", "waiting for peers / 1 peer / {n} peers"],
  ["C017", "Status bar", "ui.rs:335-346", "dm:{name} / commune:{name} / commune:-"],
  ["C018", "Status bar", "ui.rs:351-356", "{glyph}{channel} / channel:-"],
  ["C019", "Status bar", "ui.rs:362-371", "@{identity} / anonymous / daemon {version}"],
  ["C020", "Sidebar", "ui.rs:408-409", "-- dm @{name} -- / -- {commune} --"],
  ["C021", "Sidebar", "ui.rs:417", "[invite]"],
  ["C022", "Sidebar", "ui.rs:422", "[join]"],
  ["C023", "Sidebar", "ui.rs:437", "direct messages"],
  ["C024", "Sidebar", "ui.rs:446", "-- no channels --"],
  ["C025", "Sidebar", "ui.rs:473", "-- empty --"],
  ["C026", "Sidebar", "ui.rs:483-489", "[+ channel] / [ + category ]"],
  ["C027", "Sidebar", "ui.rs:501-503", "@{name} / offline"],
  ["C028", "Sidebar", "ui.rs:556", "[channel settings]"],
  ["C029", "Sidebar", "ui.rs:562", "{glyph} {name} ({kind})"],
  ["C030", "Sidebar", "ui.rs:623", "direct message with {name}"],
  ["C031", "Sidebar", "ui.rs:664-667", "online / away / dnd / offline"],
  ["C032", "Members", "ui.rs:693-695", "direct message / members {n}"],
  ["C033", "Members", "ui.rs:701", "-- no members --"],
  ["C034", "Members", "ui.rs:713", "{name} (you)"],
  ["C035", "Members", "ui.rs:729", "open profile"],
  ["C036", "Central", "ui.rs:797", "-- forum channel: no thread UI yet, text below is still signed and stored --"],
  ["C037", "Central", "ui.rs:814-827", "-- searching -- / -- no matches -- / change the find text, or clear it to read the channel"],
  ["C038", "Central", "ui.rs:849-860", "-- loading older messages -- / [ load older ]"],
  ["C039", "Central", "ui.rs:881-886", "-- no messages -- / say something to start the channel"],
  ["C040", "Central", "ui.rs:945", "that message is older than the loaded history; scroll up to load it"],
  ["C041", "Central", "ui.rs:1362-1381", "// {n} online / [{n} unread] / [channel] / rename, move or mute this channel"],
  ["C042", "Search", "ui.rs:1397-1427", "{n} results / {channel} <{name}>\\n  {preview} / #channel"],
  ["C043", "Message", "ui.rs:1488-1502", "[edited] / [mention] / [reply]"],
  ["C044", "Message", "ui.rs:1519-1522", "deleted message / | re <{name}>: {preview}"],
  ["C045", "Message", "ui.rs:1531", "[message deleted]"],
  ["C046", "Message", "ui.rs:1544-1555", "[file: {name}  {size}] / fetch and open this file"],
  ["C047", "Message", "ui.rs:1575", "[{emoji} {n}]"],
  ["C048", "Message", "ui.rs:1611-1644", "[reply] / +1 / :joy: / :tada: / [edit] / [delete]"],
  ["C049", "Message", "ui.rs:1718", "{author} [{presence}]"],
  ["C050", "Composer", "ui.rs:1841-1843", "-- {name} is typing / -- {name} and {name} are typing / -- {n} others are typing"],
  ["C051", "Composer", "ui.rs:1852-1871", "| re <{name}>: {preview} / | edit: {preview} / [x]"],
  ["C052", "Composer", "ui.rs:1886-1887", "-- sending {n} attachment{s} --"],
  ["C053", "Composer", "ui.rs:1905", "[file: {name}  {size}]"],
  ["C054", "Composer", "ui.rs:1929-1951", "[ attach ] / read a file and send it with the next message / /path/to/file / [ add ]"],
  ["C055", "Composer", "ui.rs:1968-2007", "> / message / [ send ] / enter: send   shift+enter: newline"],
  ["C056", "Composer", "ui.rs:1994", "pasted {n} lines; enter sends the whole block, shift+enter adds a line"],
  ["C057", "Voice", "ui.rs:1057-1066", "[ leave call ] / [ join call ]"],
  ["C058", "Voice", "ui.rs:1088-1096", "[ mute: on/off ] / [ deafen: on/off ] / [ ptt: on/off ]"],
  ["C059", "Voice", "ui.rs:1107-1123", "not in this call; the flags above are remembered and published when you join / push-to-talk is on: hold F8 to transmit / -- no call in progress --"],
  ["C060", "Voice", "ui.rs:1141", "{n}/6  mesh  master {name}  backup {name}"],
  ["C061", "Voice", "ui.rs:1151-1154", "audio: backend={}  peers={}  latency={}ms  xruns={} / audio: waiting for the daemon's audio service"],
  ["C062", "Voice", "ui.rs:1259-1265", "link: webrtc  rtt={}ms  lost={}  direct/relayed / link: {transport}  rtt=-  lost=-  relay=unknown"],
  ["C063", "Voice", "ui.rs:1276-1293", "e2ee: active  epoch={} / ! e2ee: no media key for this call; media is not flowing  epoch=0 / ! e2ee: a peer has no usable media key; some media is dropped  epoch={} / ! e2ee: {n} media frame(s) dropped for a missing key, wrong epoch, replay or failed tag"],
  ["C064", "Voice", "ui.rs:1188", "! media: {error}"],
  ["C065", "Voice", "ui.rs:1203-1216", "[master] / [backup] / [spk] / [mute] / [deaf] / [ptt]"],
  ["C066", "Dialogs", "ui.rs:2119-2126", "create commune / create channel / create category / channel settings / join commune / invite / config / profile"],
  ["C067", "Dialogs", "ui.rs:2142-2197", "commune name / channel name / category name / [ create ]"],
  ["C068", "Dialogs", "ui.rs:2185-2284", "no channel selected / that channel no longer exists / identity {id} / name / [ unmute channel ] / [ mute channel ] / [ apply ] / [ close ] / deleting a channel is not implemented; the log is append-only"],
  ["C069", "Dialogs", "ui.rs:2290-2342", "paste an invite code / [ join ] / an invite contains your current peer addresses, create one, then send it out of band / no dialable address yet, so an invite would be dead on arrival: go online from settings > network first / [ create invite ] / [ copy ] / [ create another ]"],
  ["C070", "Dialogs", "ui.rs:2185-2199", "forum channels exist in the tree but have no thread UI yet"],
  ["C071", "Settings", "ui.rs:2844-2915", "[profile] [notifications] [appearance] [policy] [network] [about] / display name / [ save name ] / presence / the display name is per commune and is signed into the log / identity {} / public key {}"],
  ["C072", "Settings", "ui.rs:2925-3004", "desktop notifications / do not disturb / dnd and quiet hours suppress in-app alerts as well as desktop popups / quiet hours (UTC, HH:MM) / to / 22:00 / 07:00 / the daemon has no timezone database, so this window is UTC / [ unmute this commune ] / [ mute this commune ] / muted channels / [ unmute ] / member panel / theme / one monospace face, reverse-video selection, brackets over glyphs"],
  ["C073", "Settings", "ui.rs:3034-3096", "not loaded yet; select a commune and reopen this panel / guild {} / {} / client   floor {} / axis guild client floor effective raised / raised by client: {} / read model only; policy enforcement, signed policy events and media keys are not implemented"],
  ["C074", "Settings", "ui.rs:3107-3203", "daemon {} / data {} / listen / dial / optional, for a peer that cannot be discovered / space separated addresses; /ip4/0.0.0.0/tcp/0 lets the OS pick a port, and peers on the same LAN also find each other over mDNS / create or join a commune before going online / net:online / [ go offline ] / net:offline / [ go online ] / listen addresses / (none yet) / peers / relay-only mode and hiding your IP are not implemented; peers dial the addresses above / [ refresh ] / [ shutdown daemon ]"],
  ["C075", "Settings", "ui.rs:3210-3232", "ovvc // a terminal for peers / signed append-only log, per-commune lamport clocks, libp2p transport / forums, media playback and moderation have no backing yet; the UI shows them as placeholders"],
  ["C076", "Profile", "ui.rs:2487-2569", "no profile selected / {name} (you) / id {} / joined {} / messages {} / last activity {} {} / last activity never / this profile has never been published / -- loading profile -- / -- profile unavailable -- / [ retry ]"],
  ["C077", "Profile", "ui.rs:2582-2615", "about / a short introduction / pronouns / they/them / links (one http(s) link per line) / https://example.com / about {} / 4096 bytes, up to 5 links of 512 bytes / [ saving... ] / [ save ] / [ cancel ]"],
  ["C078", "Profile", "ui.rs:2653-2715", "(no about) / (none) / links / [ edit profile ] / [ opening... ] / [ message ] / [ close ]"],
  ["C079", "Wizard", "ui.rs:3259-3295", "-- getting started -- / ovvc / a terminal for peers / you hold your own identity, and every commune you join keeps a signed log on your machine / this window sets up a display name and walks through the privacy options before you create or join a commune; the options that have no backing say so / theme / [ begin ] / [ skip ] / profile / display name / the name is stored per commune, signed into the log, and shown instead of your key / your identity: {} / [ back ] / [ next ]"],
  ["C080", "Wizard", "ui.rs:3328-3383", "privacy and security / hide my IP from peers / no backing yet: the daemon advertises and dials direct addresses / relay only / no relay service exists yet and this choice is not saved past this window; the daemon always dials direct / let commune members see my presence / not saved yet: presence is shown to commune members regardless of this box / send anonymous usage data / ovvc collects no telemetry; this toggle is a placeholder / block list: not implemented yet, no one can be blocked from here / invite policy: invites are bearer codes, so anyone holding one can join / ready / no display name set / display name: {} / the name is applied to the first commune you open; you can change it per commune later / [ create commune ] / [ join with an invite ] / [ finish ]"],
  ["C081", "Tray", "tray.rs:139", "Open ovvc GUI"],
  ["C082", "Tray", "tray.rs:39-45", "{n} peer(s)  |  ovvc-daemon {version}"],
  ["C083", "Tray", "tray.rs:153", "Quit daemon"],
  ["C084", "Theme", "ovvc-theme/src/lib.rs:159-163", "Green phosphor on black, the original palette / Amber and cream on near-black, a warm CRT terminal / Cool cyan and blue on near-black / Dark ink on warm paper, a light terminal"],
  ["C085", "Theme", "ui.rs:2418-2443", "[ Phosphor ] / [ Amber ] / [ Ice ] / [ Paper ] / saved to {path} / the built-in palette"],
  ["C086", "Errors", "app.rs:536-537", "the daemon did not report a listen address within ten seconds"],
  ["C087", "Errors", "app.rs:1269-1271", "no dialable address yet: take the commune online before creating an invite"],
  ["C088", "Errors", "state.rs:1449", "the invite named a commune the daemon could not load"],
  ["C089", "Notices", "state.rs:1483-1490", "connecting: waiting for the daemon to report a listen address / offline"],
  ["C090", "Notices", "state.rs:1152-1179", "attached {name} ({size}) / could not attach {path}: {error} / saved {name} to {path} / saved {path}, but could not open it: {error} / could not fetch {name}: {error}"],
  ["C091", "Notices", "state.rs:1517-1546", "profile saved / dm with {name}"],
  ["C092", "Notices", "state.rs:2003-2013", "mentioned you / replied to you / {who} {what} in #{channel}: {excerpt}"],
  ["C093", "Notices", "app.rs:993", "fetching {name}..."],
  ["C094", "Placeholders", "ui.rs:3034", "not loaded yet; select a commune and reopen this panel"],
  ["C095", "Placeholders", "ui.rs:3096", "read model only; policy enforcement, signed policy events and media keys are not implemented"],
  ["C096", "Placeholders", "ui.rs:3194", "relay-only mode and hiding your IP are not implemented; peers dial the addresses above"],
  ["C097", "Placeholders", "ui.rs:3232", "forums, media playback and moderation have no backing yet; the UI shows them as placeholders"],
  ["C098", "Placeholders", "ui.rs:2185", "forum channels exist in the tree but have no thread UI yet"],
  ["C099", "Placeholders", "ui.rs:2284", "deleting a channel is not implemented; the log is append-only"]
];

let FONTS = null;
let STYLES = { paint: {}, text: {} };
let MASTERS = {};
let BUILD_WARNINGS = [];

// ---------------------------------------------------------------------------
// Small utilities
// ---------------------------------------------------------------------------

function parseHex(hex) {
  const value = hex.replace("#", "");
  return {
    r: parseInt(value.slice(0, 2), 16) / 255,
    g: parseInt(value.slice(2, 4), 16) / 255,
    b: parseInt(value.slice(4, 6), 16) / 255
  };
}

function solid(hex, opacity) {
  return { type: "SOLID", color: parseHex(hex), opacity: opacity === undefined ? 1 : opacity };
}

function mix(a, b, amount) {
  const ca = parseHex(a), cb = parseHex(b);
  const ch = (x, y) => Math.round((x + (y - x) * amount) * 255);
  return "#" + [ch(ca.r, cb.r), ch(ca.g, cb.g), ch(ca.b, cb.b)]
    .map((n) => n.toString(16).padStart(2, "0")).join("");
}

function scale(hex, factor) {
  return mix("#000000", hex, factor);
}

function luminance(hex) {
  const c = parseHex(hex);
  const lin = (v) => (v <= 0.04045 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4));
  return 0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b);
}

function contrastText(hex) {
  return luminance(hex) > 0.45 ? "#080c09" : "#ffffff";
}

function isAutoLayout(node) {
  return !!node && (node.layoutMode === "HORIZONTAL" || node.layoutMode === "VERTICAL");
}

function setXY(node, x, y) {
  if (x !== undefined) node.x = x;
  if (y !== undefined) node.y = y;
}

function fontFor(kind, weight, italic) {
  const set = kind === "sans" ? FONTS.sans : FONTS.mono;
  if (weight === "bold") return italic ? (set.boldItalic || set.bold || set.regular) : (set.bold || set.regular);
  return italic ? (set.italic || set.regular) : set.regular;
}

function addText(parent, name, characters, opts) {
  opts = opts || {};
  const node = figma.createText();
  node.name = name;
  node.fontName = fontFor(opts.font || "mono", opts.weight || "regular", !!opts.italic);
  node.characters = characters;
  node.fontSize = opts.size === undefined ? TYPE.body : opts.size;
  node.fills = [solid(opts.color || C.text)];
  node.lineHeight = { unit: "PIXELS", value: opts.lineHeight || Math.max(1, Math.round(node.fontSize * 1.35)) };
  node.letterSpacing = { unit: "PIXELS", value: opts.tracking || 0 };
  if (opts.align) node.textAlignHorizontal = opts.align;
  if (opts.width) {
    node.textAutoResize = "HEIGHT";
    node.resize(opts.width, 10);
  } else {
    node.textAutoResize = "WIDTH_AND_HEIGHT";
  }
  parent.appendChild(node);
  if (!isAutoLayout(parent)) setXY(node, opts.x, opts.y);
  if (opts.stretch && isAutoLayout(parent)) node.layoutAlign = "STRETCH";
  return node;
}

function addFrame(parent, name, x, y, w, h, opts) {
  opts = opts || {};
  const node = figma.createFrame();
  node.name = name;
  node.resize(w, h);
  node.fills = opts.fill ? [solid(opts.fill)] : [];
  node.strokes = opts.stroke ? [solid(opts.stroke)] : [];
  if (opts.stroke) {
    node.strokeWeight = opts.strokeWeight || 1;
    node.strokeAlign = "INSIDE";
  }
  node.cornerRadius = opts.radius || 0;
  node.clipsContent = !!opts.clip;
  parent.appendChild(node);
  if (!isAutoLayout(parent)) setXY(node, x, y);
  return node;
}

function addAuto(parent, name, direction, opts) {
  opts = opts || {};
  const node = figma.createFrame();
  node.name = name;
  node.fills = opts.fill ? [solid(opts.fill)] : [];
  node.strokes = opts.stroke ? [solid(opts.stroke)] : [];
  if (opts.stroke) {
    node.strokeWeight = opts.strokeWeight || 1;
    node.strokeAlign = "INSIDE";
  }
  node.cornerRadius = opts.radius || 0;
  node.layoutMode = direction;
  node.primaryAxisSizingMode = opts.primary || "AUTO";
  node.counterAxisSizingMode = opts.counter || "AUTO";
  node.itemSpacing = opts.gap === undefined ? 0 : opts.gap;
  node.paddingLeft = opts.padX === undefined ? (opts.pad || 0) : opts.padX;
  node.paddingRight = opts.padX === undefined ? (opts.pad || 0) : opts.padX;
  node.paddingTop = opts.padY === undefined ? (opts.pad || 0) : opts.padY;
  node.paddingBottom = opts.padY === undefined ? (opts.pad || 0) : opts.padY;
  node.primaryAxisAlignItems = opts.justify || "MIN";
  node.counterAxisAlignItems = opts.align || "CENTER";
  if (opts.wrap) node.layoutWrap = "WRAP";
  node.clipsContent = !!opts.clip;
  if (opts.w || opts.h) node.resize(opts.w || 100, opts.h || 100);
  parent.appendChild(node);
  if (isAutoLayout(parent)) {
    if (opts.grow) node.layoutGrow = 1;
    if (opts.stretch) node.layoutAlign = "STRETCH";
  }
  if (!isAutoLayout(parent)) setXY(node, opts.x, opts.y);
  return node;
}

function addSpacer(parent, grow) {
  const node = figma.createFrame();
  node.name = "Spacer";
  node.fills = [];
  node.strokes = [];
  node.resize(1, 1);
  parent.appendChild(node);
  node.layoutGrow = grow === undefined ? 1 : grow;
  node.layoutAlign = "STRETCH";
  return node;
}

function addHRule(parent, color, opts) {
  opts = opts || {};
  const node = figma.createFrame();
  node.name = "Rule / horizontal";
  node.fills = [solid(color || C.border)];
  node.strokes = [];
  node.resize(1, opts.weight || 1);
  parent.appendChild(node);
  if (isAutoLayout(parent)) {
    if (parent.layoutMode === "HORIZONTAL") node.layoutGrow = 1;
    else node.layoutAlign = "STRETCH";
  }
  return node;
}

function addVRule(parent, color, opts) {
  opts = opts || {};
  const node = figma.createFrame();
  node.name = "Rule / vertical";
  node.fills = [solid(color || C.border)];
  node.strokes = [];
  node.resize(opts.weight || 1, 1);
  parent.appendChild(node);
  node.layoutAlign = "STRETCH";
  node.layoutGrow = 0;
  return node;
}

function addSectionHeader(parent, title, color) {
  const row = addAuto(parent, "Section header / " + (title || "rule"), "HORIZONTAL", {
    gap: 5, pad: 0, align: "CENTER", stretch: true
  });
  if (title) addText(row, "Section title", title.toLowerCase(), { size: TYPE.small, color: color || C.muted });
  addHRule(row, color || C.border);
  return row;
}

function addBracketButton(parent, label, opts) {
  opts = opts || {};
  const button = addAuto(parent, "Button / " + label, "HORIZONTAL", {
    gap: 0, padX: opts.padX === undefined ? 5 : opts.padX, padY: opts.padY === undefined ? 2 : opts.padY,
    fill: opts.fill, stroke: opts.stroke, align: "CENTER"
  });
  addText(button, "Label", label, {
    size: opts.size || TYPE.button,
    color: opts.color || C.text,
    weight: opts.weight || "regular"
  });
  return button;
}

function addField(parent, name, width, height, text, opts) {
  opts = opts || {};
  const field = addFrame(parent, name, 0, 0, width, height, {
    fill: opts.fill || C.input,
    stroke: opts.stroke || C.border,
    strokeWeight: 1
  });
  addText(field, "Field text", text, {
    x: 6,
    y: Math.max(1, Math.round((height - (opts.size || TYPE.body) * 1.2) / 2)),
    size: opts.size || TYPE.body,
    color: opts.color || C.muted
  });
  return field;
}

function addMiniSpinner(parent) {
  const grid = addFrame(parent, "Loading icon / 3x3", 0, 0, 14, 14, {});
  for (let i = 0; i < 9; i++) {
    const cell = figma.createRectangle();
    cell.name = "Cell " + (i + 1);
    cell.resize(4, 4);
    cell.x = (i % 3) * 5;
    cell.y = Math.floor(i / 3) * 5;
    cell.cornerRadius = 1;
    cell.fills = [solid(i === 4 ? LOADING.head : LOADING.resting)];
    grid.appendChild(cell);
  }
  return grid;
}

function addAvatar(parent, name, color, presence) {
  const size = TYPE.avatar;
  const tile = addFrame(parent, "Avatar / " + name, 0, 0, size, size, {
    fill: C.input,
    stroke: scale(color, 0.5),
    strokeWeight: 1
  });
  tile.clipsContent = true;
  let hash = 0x811c9dc5;
  const seed = String(name);
  for (let i = 0; i < seed.length; i++) {
    hash ^= seed.charCodeAt(i);
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  const bits = [];
  for (let i = 0; i < 15; i++) {
    hash ^= hash << 13; hash ^= hash >>> 17; hash ^= hash << 5; hash >>>= 0;
    bits.push((hash & 1) === 1);
  }
  if (!bits.some(Boolean)) bits[7] = true;
  const pad = Math.max(2, Math.round(size * 0.12));
  const cell = (size - pad * 2) / 5;
  for (let row = 0; row < 5; row++) {
    for (let column = 0; column < 3; column++) {
      if (!bits[row * 3 + column]) continue;
      for (const xIndex of [column, 4 - column]) {
        const rect = figma.createRectangle();
        rect.name = "Identicon cell";
        rect.resize(Math.max(1, cell - 1), Math.max(1, cell - 1));
        rect.x = pad + xIndex * cell;
        rect.y = pad + row * cell;
        rect.cornerRadius = 0;
        rect.fills = [solid(color)];
        tile.appendChild(rect);
      }
    }
  }
  const pip = Math.max(6, Math.min(11, size * 0.22));
  const pipBacking = figma.createRectangle();
  pipBacking.name = "Presence pip backing";
  pipBacking.resize(pip + 2, pip + 2);
  pipBacking.x = size - pip - 3;
  pipBacking.y = size - pip - 3;
  pipBacking.fills = [solid(C.input)];
  tile.appendChild(pipBacking);
  const pipRect = figma.createRectangle();
  pipRect.name = "Presence pip / " + (presence || "Offline");
  pipRect.resize(pip, pip);
  pipRect.x = size - pip - 2;
  pipRect.y = size - pip - 2;
  pipRect.fills = [solid((PRESENCE[presence] || PRESENCE.Offline).color)];
  tile.appendChild(pipRect);
  return tile;
}

function addTbd(parent, x, y, note) {
  const tag = addFrame(parent, "Tag / Copy TBD", x, y, 132, 22, {
    fill: null, stroke: C.yellow, strokeWeight: 1
  });
  addText(tag, "Tag text", note || "Copy TBD", { x: 6, y: 3, size: 10, color: C.yellow });
  return tag;
}

function addNote(parent, name, text, x, y, width, opts) {
  opts = opts || {};
  return addText(parent, name, text, {
    x, y, width: width || 600, size: opts.size || TYPE.small,
    color: opts.color || C.muted, font: opts.font || "mono"
  });
}

// ---------------------------------------------------------------------------
// Fonts and styles
// ---------------------------------------------------------------------------

async function chooseFont() {
  const available = await figma.listAvailableFontsAsync();
  const families = new Map();
  for (const item of available) {
    const family = item.fontName.family;
    if (!families.has(family)) families.set(family, new Set());
    families.get(family).add(item.fontName.style);
  }
  const monoPrefs = ["Hack", "JetBrains Mono", "IBM Plex Mono", "Roboto Mono", "Source Code Pro", "Space Mono", "Inconsolata", "Courier New", "Liberation Mono", "DejaVu Sans Mono"];
  const sansPrefs = ["Inter", "Roboto", "IBM Plex Sans", "Source Sans 3", "Helvetica Neue", "Arial", "Ubuntu"];
  function pickFamily(prefs, monoOnly) {
    for (const name of prefs) if (families.has(name)) return name;
    for (const name of families.keys()) {
      const lower = name.toLowerCase();
      if (monoOnly ? lower.includes("mono") : true) return name;
    }
    return families.keys().next().value;
  }
  function pickStyle(family, prefs) {
    const styles = families.get(family) || new Set(["Regular"]);
    for (const style of prefs) if (styles.has(style)) return style;
    return styles.values().next().value || "Regular";
  }
  const monoFamily = pickFamily(monoPrefs, true) || "Inter";
  const sansFamily = pickFamily(sansPrefs, false) || monoFamily;
  const monoRegular = { family: monoFamily, style: pickStyle(monoFamily, ["Regular", "Book", "Roman", "Medium"]) };
  const monoBold = { family: monoFamily, style: pickStyle(monoFamily, ["Bold", "SemiBold", "Semibold", "Medium", "Regular"]) };
  const monoItalic = { family: monoFamily, style: pickStyle(monoFamily, ["Italic", "Oblique", "Regular"]) };
  const monoBoldItalic = { family: monoFamily, style: pickStyle(monoFamily, ["Bold Italic", "Bold Oblique", "Bold", "Italic", "Regular"]) };
  const sansRegular = { family: sansFamily, style: pickStyle(sansFamily, ["Regular", "Book", "Roman", "Medium"]) };
  const sansBold = { family: sansFamily, style: pickStyle(sansFamily, ["Bold", "SemiBold", "Semibold", "Medium", "Regular"]) };
  const sansItalic = { family: sansFamily, style: pickStyle(sansFamily, ["Italic", "Oblique", "Regular"]) };
  const sansBoldItalic = { family: sansFamily, style: pickStyle(sansFamily, ["Bold Italic", "Bold Oblique", "Bold", "Italic", "Regular"]) };
  const unique = new Map();
  for (const font of [monoRegular, monoBold, monoItalic, monoBoldItalic, sansRegular, sansBold, sansItalic, sansBoldItalic]) {
    unique.set(font.family + "/" + font.style, font);
  }
  for (const font of unique.values()) {
    try { await figma.loadFontAsync(font); } catch (error) {
      BUILD_WARNINGS.push("Could not load font " + font.family + " " + font.style + ": " + String(error));
    }
  }
  return {
    mono: { regular: monoRegular, bold: monoBold, italic: monoItalic, boldItalic: monoBoldItalic },
    sans: { regular: sansRegular, bold: sansBold, italic: sansItalic, boldItalic: sansBoldItalic },
    names: { mono: monoFamily, sans: sansFamily },
    available
  };
}

function buildStyles() {
  const paint = {};
  for (const key of Object.keys(PALETTES)) {
    const palette = PALETTES[key];
    for (const field of COLOR_FIELDS) {
      const style = figma.createPaintStyle();
      style.name = "ovvc/" + key + "/colors." + field;
      style.paints = [solid(palette.colors[field])];
      style.description = palette.label + " " + field + " " + palette.colors[field] + " from crates/ovvc-theme/src/lib.rs";
      paint[key + "." + field] = style;
    }
    palette.authors.forEach((hex, index) => {
      const style = figma.createPaintStyle();
      style.name = "ovvc/" + key + "/authors." + index;
      style.paints = [solid(hex)];
      style.description = palette.label + " author colour " + index + " " + hex;
      paint[key + ".authors." + index] = style;
    });
    for (const field of ["resting", "trail", "head"]) {
      const style = figma.createPaintStyle();
      style.name = "ovvc/" + key + "/loading." + field;
      style.paints = [solid(palette.loading[field])];
      style.description = palette.label + " loading " + field + " " + palette.loading[field] + " from crates/ovvc-gui/src/loading.rs";
      paint[key + ".loading." + field] = style;
    }
  }
  const tray = figma.createPaintStyle();
  tray.name = "ovvc/tray/neonGreen";
  tray.paints = [solid("#39ff14")];
  tray.description = "Hardcoded tray icon neon green from crates/ovvc-daemon/src/tray.rs:36";
  paint["tray.neonGreen"] = tray;

  const text = {};
  for (const spec of TEXT_STYLES) {
    const style = figma.createTextStyle();
    style.name = "ovvc/type/" + spec.name;
    style.fontName = fontFor("mono", spec.weight, false);
    style.fontSize = spec.size;
    style.lineHeight = { unit: "PIXELS", value: Math.max(1, Math.round(spec.size * 1.35)) };
    style.letterSpacing = { unit: "PIXELS", value: spec.tracking || 0 };
    try { style.fills = [solid(spec.color)]; } catch (error) { BUILD_WARNINGS.push("Text style fill skipped: " + String(error)); }
    style.description = "ovvc " + spec.name + " " + spec.size + " px monospace from crates/ovvc-theme/src/lib.rs:298-319";
    text[spec.name] = style;
  }
  STYLES = { paint, text };
}

async function applyPaintStyle(node, key) {
  const style = STYLES.paint[key];
  if (!style) return;
  try { await node.setFillStyleIdAsync(style.id); } catch (error) {
    BUILD_WARNINGS.push("Paint style " + key + " not bound: " + String(error));
  }
}

async function applyTextStyle(node, name) {
  const style = STYLES.text[name];
  if (!style) return;
  try { await node.setTextStyleIdAsync(style.id); } catch (error) {
    BUILD_WARNINGS.push("Text style " + name + " not bound: " + String(error));
  }
}

// ---------------------------------------------------------------------------
// Page and section helpers
// ---------------------------------------------------------------------------

function addPageRoot(host, name, width, height, fill) {
  const root = addFrame(host, name, 0, 0, width, height, { fill });
  root.clipsContent = false;
  try {
    root.layoutGrids = [{
      pattern: "GRID", sectionSize: 8, visible: true,
      color: { r: 1, g: 1, b: 1, a: 0.045 }
    }];
  } catch (error) { /* layout grids are cosmetic */ }
  return root;
}

function addPageHeader(root, title, description, width) {
  addText(root, "Page / title", title, {
    x: 80, y: 52, size: 32, color: C.bright, weight: "bold"
  });
  addText(root, "Page / description", description, {
    x: 80, y: 104, width: width - 160, size: 14, color: C.muted, font: "sans"
  });
  addFrame(root, "Page / rule", 80, 162, width - 160, 1, { fill: C.border });
}

function addSectionTitle(root, title, x, y, note, width) {
  addText(root, "Section / " + title, title, { x, y, size: 20, color: C.bright, weight: "bold" });
  if (note) addText(root, "Section / " + title + " note", note, {
    x, y: y + 30, width: width || 760, size: 11, color: C.muted, font: "sans"
  });
  addFrame(root, "Section / " + title + " rule", x, y + (note ? 58 : 34), width || 760, 1, { fill: C.border });
}

function addSwatchRow(parent, x, y, field, hex, styleKey, colorForText) {
  const swatch = addFrame(parent, "Swatch / " + field, x, y, 24, 24, {
    fill: hex, stroke: C.border, strokeWeight: 1
  });
  if (styleKey) applyPaintStyle(swatch, styleKey);
  addText(parent, "Swatch label / " + field, field, {
    x: x + 34, y: y + 1, size: 10, color: C.text
  });
  addText(parent, "Swatch hex / " + field, hex, {
    x: x + 34, y: y + 14, size: 9, color: C.muted
  });
  return swatch;
}

function addThemeColumn(root, key, x, y, width) {
  const palette = PALETTES[key];
  addText(root, "Theme / " + key + " / title", palette.label, {
    x, y, size: 18, color: C.bright, weight: "bold"
  });
  addText(root, "Theme / " + key + " / description", palette.description, {
    x, y: y + 25, width, size: 10, color: C.muted, font: "sans"
  });
  let cursor = y + 58;
  for (const field of COLOR_FIELDS) {
    addSwatchRow(root, x, cursor, field, palette.colors[field], key + "." + field);
    cursor += 27;
  }
  addText(root, "Theme / " + key + " / authors label", "authors", {
    x, y: cursor + 4, size: 10, color: C.muted
  });
  palette.authors.forEach((hex, index) => {
    const swatch = addFrame(root, "Author swatch / " + key + " / " + index, x + index * 30, cursor + 20, 24, 24, {
      fill: hex, stroke: C.border, strokeWeight: 1
    });
    applyPaintStyle(swatch, key + ".authors." + index);
  });
  cursor += 54;
  addText(root, "Theme / " + key + " / loading label", "loading active / trail / resting", {
    x, y: cursor + 4, size: 10, color: C.muted
  });
  ["head", "trail", "resting"].forEach((field, index) => {
    const hex = palette.loading[field];
    const swatch = addFrame(root, "Loading swatch / " + key + " / " + field, x + index * 40, cursor + 20, 30, 24, {
      fill: hex, stroke: C.border, strokeWeight: 1
    });
    applyPaintStyle(swatch, key + ".loading." + field);
    addText(root, "Loading swatch label / " + key + " / " + field, field, {
      x: x + index * 40, y: cursor + 47, size: 9, color: C.faint
    });
  });
  return cursor + 72;
}

// ---------------------------------------------------------------------------
// Components
// ---------------------------------------------------------------------------

function makeButtonVariant(kind, state) {
  const labels = { Primary: "[ send ]", Secondary: "[ config ]", Ghost: "[ reply ]", Danger: "[ delete ]" };
  let fill = null, stroke = null, textColor = C.text;
  if (kind === "Primary") {
    fill = state === "Hover" || state === "Active" ? C.accent_dim : C.selection_background;
    stroke = state === "Hover" || state === "Active" ? C.accent : null;
    textColor = state === "Disabled" ? C.faint : (state === "Hover" || state === "Active" ? C.bright : C.selection_foreground);
    if (state === "Disabled") { fill = C.input; stroke = null; }
  } else if (kind === "Secondary") {
    fill = state === "Hover" ? C.hover : (state === "Active" ? C.accent_dim : (state === "Disabled" ? C.panel : C.input));
    stroke = state === "Active" ? C.accent : (state === "Disabled" ? null : C.border);
    textColor = state === "Disabled" ? C.faint : (state === "Hover" || state === "Active" ? C.bright : C.text);
  } else if (kind === "Ghost") {
    fill = state === "Hover" ? C.hover : (state === "Active" ? C.accent_dim : null);
    textColor = state === "Disabled" ? C.faint : (state === "Hover" || state === "Active" ? C.bright : C.muted);
  } else {
    fill = state === "Hover" ? mix(C.red, C.background, 0.12) : (state === "Active" ? C.red : null);
    stroke = state === "Disabled" ? C.border : C.red;
    textColor = state === "Disabled" ? C.faint : (state === "Active" ? C.background : C.red);
  }
  const component = figma.createComponent();
  component.name = "Kind=" + kind + ", State=" + state;
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 5;
  component.paddingRight = 5;
  component.paddingTop = 2;
  component.paddingBottom = 2;
  component.itemSpacing = 0;
  component.counterAxisAlignItems = "CENTER";
  component.fills = fill ? [solid(fill)] : [];
  component.strokes = stroke ? [solid(stroke)] : [];
  if (stroke) { component.strokeWeight = 1; component.strokeAlign = "INSIDE"; }
  addText(component, "Label", labels[kind], { size: TYPE.button, color: textColor });
  return component;
}

function makeIconVariant(name, label) {
  const component = figma.createComponent();
  component.name = "Icon=" + name;
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 5;
  component.paddingRight = 5;
  component.paddingTop = 2;
  component.paddingBottom = 2;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [];
  component.strokes = [];
  addText(component, "Label", label, { size: TYPE.status, color: C.muted });
  return component;
}

function makeInputVariant(state) {
  const component = figma.createComponent();
  component.name = "State=" + state;
  component.resize(240, 24);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.paddingLeft = 6;
  component.paddingRight = 6;
  component.paddingTop = 3;
  component.paddingBottom = 3;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [solid(state === "Disabled" ? C.panel : C.input)];
  component.strokes = [solid(state === "Focus" ? C.accent : C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addText(component, "Placeholder", "message", {
    size: TYPE.body, color: state === "Focus" ? C.bright : (state === "Disabled" ? C.faint : C.muted)
  });
  return component;
}

function makeTabVariant(state) {
  const component = figma.createComponent();
  component.name = "State=" + state;
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 5;
  component.paddingRight = 5;
  component.paddingTop = 2;
  component.paddingBottom = 2;
  component.fills = state === "Selected" ? [solid(C.selection_background)] : [];
  component.strokes = [];
  addText(component, "Label", "[profile]", {
    size: TYPE.status, color: state === "Selected" ? C.selection_foreground : C.muted
  });
  return component;
}

function makeCommuneVariant(state) {
  const component = figma.createComponent();
  component.name = "State=" + state;
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 5;
  component.paddingRight = 5;
  component.paddingTop = 2;
  component.paddingBottom = 2;
  component.fills = state === "Selected" ? [solid(C.accent_dim)] : [];
  component.strokes = [];
  addText(component, "Label", "[1] late night devs", {
    size: TYPE.button,
    color: state === "Selected" || state === "Unread" ? C.bright : C.text
  });
  return component;
}

function makeDmVariant(state) {
  const component = figma.createComponent();
  component.name = "State=" + state;
  component.resize(200, 22);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.paddingLeft = 6;
  component.paddingRight = 6;
  component.counterAxisAlignItems = "CENTER";
  component.fills = state === "Selected" ? [solid(C.selection_background)] : [];
  component.strokes = [];
  addText(component, "Label", "* dm @ada", {
    size: TYPE.button,
    color: state === "Selected" ? C.selection_foreground : (state === "Unread" ? C.bright : C.muted)
  });
  return component;
}

function makeChannelVariant(kind, state) {
  const names = { Text: "general", Announcement: "announcements", Voice: "standup", Forum: "forum" };
  const glyph = CHANNEL_KINDS[kind].glyph;
  const component = figma.createComponent();
  component.name = "Kind=" + kind + ", State=" + state;
  component.resize(200, 22);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.paddingLeft = 6;
  component.paddingRight = 6;
  component.counterAxisAlignItems = "CENTER";
  component.itemSpacing = 0;
  component.fills = state === "Selected" ? [solid(C.selection_background)] : (state === "Hover" ? [solid(C.hover)] : []);
  component.strokes = [];
  let color = C.muted;
  if (state === "Selected") color = C.selection_foreground;
  else if (state === "Unread") color = C.bright;
  else if (state === "Muted") color = C.faint;
  const suffix = state === "Muted" ? " [m]" : "";
  addText(component, "Label", glyph + " " + names[kind] + suffix, { size: TYPE.button, color });
  if (state === "Unread") {
    addSpacer(component);
    addText(component, "Unread count", "[3]", { size: TYPE.status, color: C.yellow });
  }
  return component;
}

function makeMessageVariant(state) {
  const component = figma.createComponent();
  component.name = "State=" + state;
  component.resize(700, 60);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "AUTO";
  component.itemSpacing = 6;
  component.counterAxisAlignItems = "MIN";
  component.fills = [];
  component.strokes = [];
  addAvatar(component, "Ada", PALETTES.phosphor.authors[1], "Online");
  const content = addAuto(component, "Message content", "VERTICAL", {
    gap: 2, pad: 0, align: "MIN", grow: 1
  });
  const head = addAuto(content, "Message head", "HORIZONTAL", {
    gap: 5, pad: 0, align: "CENTER", stretch: true
  });
  addText(head, "Author", "Ada", {
    size: TYPE.body, color: PALETTES.phosphor.authors[1], weight: "bold"
  });
  if (state === "Edited") addText(head, "Edited", "[edited]", { size: TYPE.small, color: C.faint });
  addSpacer(head);
  addText(head, "Time", "21:08", { size: TYPE.small, color: C.muted });
  addText(content, "Body", state === "Deleted" ? "[message deleted]" : "the loader is eight frames, 140 ms each.", {
    size: TYPE.body,
    color: state === "Deleted" ? C.faint : C.text,
    italic: state === "Deleted",
    width: 620
  });
  if (state !== "Deleted") addText(content, "Reactions", "[+1 3]", { size: TYPE.small, color: C.bright });
  return component;
}

function makeMemberVariant(presence) {
  const data = PRESENCE[presence];
  const component = figma.createComponent();
  component.name = "Presence=" + presence;
  component.resize(170, 22);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.itemSpacing = 4;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [];
  component.strokes = [];
  addText(component, "Presence glyph", data.glyph, { size: TYPE.ui12, color: data.color });
  addText(component, "Name", "Ada", {
    size: TYPE.ui12, color: presence === "Offline" ? C.faint : C.text
  });
  return component;
}

function makeVoiceTileVariant(state) {
  const component = figma.createComponent();
  component.name = "State=" + state;
  component.resize(180, 64);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.paddingLeft = 6;
  component.paddingRight = 6;
  component.paddingTop = 6;
  component.paddingBottom = 6;
  component.itemSpacing = 8;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [solid(C.panel)];
  component.strokes = [solid(state === "Speaking" ? C.accent : C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addAvatar(component, "Ada", PALETTES.phosphor.authors[1], "Online");
  const col = addAuto(component, "Voice tile text", "VERTICAL", { gap: 2, pad: 0, align: "MIN", grow: 1 });
  addText(col, "Name", "Ada", { size: TYPE.body, color: state === "Speaking" ? C.bright : C.text });
  const marker = state === "Muted" ? "[mute]" : (state === "Deafened" ? "[deaf]" : "[spk] [master]");
  addText(col, "Markers", marker, { size: TYPE.micro, color: state === "Speaking" ? C.bright : C.faint });
  return component;
}

function makeCallBarVariant(state) {
  const component = figma.createComponent();
  component.name = "State=" + state;
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 6;
  component.paddingRight = 6;
  component.paddingTop = 4;
  component.paddingBottom = 4;
  component.itemSpacing = 8;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [solid(C.panel)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  const on = state === "In call";
  addText(component, "Mute", "[ mute: " + (on ? "on" : "off") + " ]", { size: TYPE.status, color: on ? C.bright : C.muted });
  addText(component, "Deafen", "[ deafen: off ]", { size: TYPE.status, color: C.muted });
  addText(component, "PTT", "[ ptt: off ]", { size: TYPE.status, color: C.muted });
  addText(component, "Leave", "[ leave call ]", { size: TYPE.status, color: C.bright });
  return component;
}

function makeTooltip() {
  const component = figma.createComponent();
  component.name = "Tooltip / body";
  component.layoutMode = "VERTICAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 6;
  component.paddingRight = 6;
  component.paddingTop = 4;
  component.paddingBottom = 4;
  component.fills = [solid(C.panel)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addText(component, "Text", "The GUI is a thin client of ovvc-daemon", { size: TYPE.body, color: C.text });
  return component;
}

function makeToastVariant(kind) {
  const configs = {
    Notice: { label: "notice", color: C.accent, text: "offline" },
    Bug: { label: "! bug", color: C.red, text: "an impossible state (log: /path/to/daemon.log)" },
    Warning: { label: "! warning", color: C.yellow, text: "peer 3f2a went offline" },
    Security: { label: "! security", color: C.magenta, text: "a signature was rejected" },
    Policy: { label: "! policy", color: C.cyan, text: "the commune policy refused this action" },
    Error: { label: "! error", color: C.bright, text: "the request was refused" }
  };
  const config = configs[kind];
  const component = figma.createComponent();
  component.name = "Kind=" + kind;
  component.resize(560, 24);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 10;
  component.paddingRight = 10;
  component.paddingTop = 3;
  component.paddingBottom = 3;
  component.itemSpacing = 6;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [solid(C.background)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addText(component, "Kind", config.label, { size: TYPE.status, color: config.color, weight: "bold" });
  addText(component, "Message", config.text, { size: TYPE.status, color: C.text });
  addSpacer(component);
  addText(component, "Dismiss", "[ dismiss ]", { size: TYPE.status, color: C.muted });
  return component;
}

function makeModal() {
  const component = figma.createComponent();
  component.name = "Modal / create commune";
  component.resize(420, 210);
  component.layoutMode = "VERTICAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.paddingLeft = 12;
  component.paddingRight = 12;
  component.paddingTop = 10;
  component.paddingBottom = 10;
  component.itemSpacing = 6;
  component.counterAxisAlignItems = "MIN";
  component.fills = [solid(C.panel)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addText(component, "Title", "-- create commune --", { size: TYPE.ui14, color: C.bright });
  addText(component, "Label", "commune name", { size: TYPE.ui12, color: C.muted });
  addField(component, "Input", 240, 24, "late night devs", { color: C.text });
  addBracketButton(component, "[ create ]", { fill: C.selection_background, color: C.selection_foreground, size: TYPE.ui12 });
  addBracketButton(component, "[ close ]", { color: C.muted, size: TYPE.ui12 });
  return component;
}

function makeContextMenu() {
  const component = figma.createComponent();
  component.name = "Context menu / message";
  component.layoutMode = "VERTICAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 4;
  component.paddingRight = 4;
  component.paddingTop = 4;
  component.paddingBottom = 4;
  component.itemSpacing = 2;
  component.counterAxisAlignItems = "MIN";
  component.fills = [solid(C.panel)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  for (const label of ["[reply]", "+1", ":joy:", ":tada:", "[edit]", "[delete]"]) {
    addText(component, "Item / " + label, label, { size: TYPE.ui12, color: label === "[delete]" ? C.red : C.text });
  }
  return component;
}

function makeTrayMenu() {
  const component = figma.createComponent();
  component.name = "Tray menu / daemon";
  component.resize(280, 96);
  component.layoutMode = "VERTICAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.paddingLeft = 6;
  component.paddingRight = 6;
  component.paddingTop = 4;
  component.paddingBottom = 4;
  component.itemSpacing = 4;
  component.counterAxisAlignItems = "MIN";
  component.fills = [solid(C.panel)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addText(component, "Open", "Open ovvc GUI", { size: TYPE.ui12, color: C.text });
  addText(component, "Status", "2 peers  |  ovvc-daemon " + VERSION, { size: TYPE.status, color: C.muted });
  addHRule(component, C.border);
  addText(component, "Quit", "Quit daemon", { size: TYPE.ui12, color: C.text });
  return component;
}

function makeStatusBar() {
  const component = figma.createComponent();
  component.name = "Status bar / default";
  component.resize(1180, 22);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.paddingLeft = 10;
  component.paddingRight = 10;
  component.paddingTop = 2;
  component.paddingBottom = 2;
  component.itemSpacing = 6;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [solid(C.panel)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addText(component, "Network", "net:online", { size: TYPE.status, color: C.green });
  addText(component, "Separator 1", "|", { size: TYPE.status, color: C.border });
  addText(component, "Peers", "2 peers", { size: TYPE.status, color: C.muted });
  addText(component, "Separator 2", "|", { size: TYPE.status, color: C.border });
  addText(component, "Commune", "commune:late night devs", { size: TYPE.status, color: C.muted });
  addText(component, "Separator 3", "|", { size: TYPE.status, color: C.border });
  addText(component, "Channel", "# general", { size: TYPE.status, color: C.muted });
  addSpacer(component);
  addText(component, "Identity", "@Conleth", { size: TYPE.status, color: C.faint });
  addText(component, "Separator 4", "|", { size: TYPE.status, color: C.border });
  addText(component, "Daemon", "daemon " + VERSION, { size: TYPE.status, color: C.faint });
  return component;
}

function makeEmptyVariant(kind) {
  const configs = {
    Messages: ["-- no messages --", "say something to start the channel"],
    Channels: ["-- no channels --", ""],
    Matches: ["-- no matches --", "change the find text, or clear it to read the channel"],
    Members: ["-- no members --", ""]
  };
  const config = configs[kind];
  const component = figma.createComponent();
  component.name = "Kind=" + kind;
  component.resize(420, 54);
  component.layoutMode = "VERTICAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "AUTO";
  component.itemSpacing = 2;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [];
  component.strokes = [];
  addText(component, "Title", config[0], { size: TYPE.body, color: C.muted });
  if (config[1]) addText(component, "Hint", config[1], { size: TYPE.small, color: C.faint });
  return component;
}

function makeErrorVariant(kind) {
  const configs = {
    Bug: ["! bug", "an impossible state (log: /path/to/daemon.log)", C.red],
    Warning: ["! warning", "peer 3f2a went offline", C.yellow],
    Security: ["! security", "a signature was rejected", C.magenta],
    Policy: ["! policy", "the commune policy refused this action", C.cyan],
    Error: ["! error", "the request was refused", C.bright]
  };
  const config = configs[kind];
  const component = figma.createComponent();
  component.name = "Class=" + kind;
  component.resize(560, 24);
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 10;
  component.paddingRight = 10;
  component.paddingTop = 3;
  component.paddingBottom = 3;
  component.itemSpacing = 6;
  component.counterAxisAlignItems = "CENTER";
  component.fills = [solid(C.background)];
  component.strokes = [solid(C.border)];
  component.strokeWeight = 1;
  component.strokeAlign = "INSIDE";
  addText(component, "Class", config[0], { size: TYPE.status, color: config[2], weight: "bold" });
  addText(component, "Message", config[1], { size: TYPE.status, color: C.text });
  addSpacer(component);
  addText(component, "Dismiss", "[ dismiss ]", { size: TYPE.status, color: C.muted });
  return component;
}

function makeAttachmentChip() {
  const component = figma.createComponent();
  component.name = "Attachment chip / file";
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 2;
  component.paddingRight = 2;
  component.paddingTop = 1;
  component.paddingBottom = 1;
  component.fills = [];
  component.strokes = [];
  addText(component, "Label", "[file: holiday.png  1.2 MB]", { size: TYPE.small, color: C.cyan });
  return component;
}

function makeReactionChip() {
  const component = figma.createComponent();
  component.name = "Reaction chip / mine";
  component.layoutMode = "HORIZONTAL";
  component.primaryAxisSizingMode = "AUTO";
  component.counterAxisSizingMode = "AUTO";
  component.paddingLeft = 3;
  component.paddingRight = 3;
  component.paddingTop = 1;
  component.paddingBottom = 1;
  component.fills = [solid(C.accent_dim)];
  component.strokes = [];
  addText(component, "Label", "[+1 3]", { size: TYPE.small, color: C.bright });
  return component;
}

function makeSearchHit() {
  const component = figma.createComponent();
  component.name = "Search hit / result";
  component.resize(500, 46);
  component.layoutMode = "VERTICAL";
  component.primaryAxisSizingMode = "FIXED";
  component.counterAxisSizingMode = "FIXED";
  component.itemSpacing = 1;
  component.counterAxisAlignItems = "MIN";
  component.fills = [];
  component.strokes = [];
  addText(component, "Header", "# general <ada>", { size: TYPE.ui12, color: C.text });
  addText(component, "Preview", "the loader is eight frames, 140 ms each", { size: TYPE.ui12, color: C.muted });
  return component;
}

function makeLoadingIconVariant(index) {
  const state = LOADING_STATES[index];
  const component = figma.createComponent();
  component.name = "State=" + (index + 1);
  component.resize(56, 56);
  component.fills = [];
  component.strokes = [];
  const cell = 16, gap = 4;
  for (let i = 0; i < 9; i++) {
    const rect = figma.createRectangle();
    rect.name = "Cell " + (i + 1) + (i === state.head ? " / head" : (state.active.includes(i) ? " / trail" : " / resting"));
    rect.resize(cell, cell);
    rect.x = (i % 3) * (cell + gap);
    rect.y = Math.floor(i / 3) * (cell + gap);
    rect.cornerRadius = 4;
    rect.fills = [solid(i === state.head ? LOADING.head : (state.active.includes(i) ? LOADING.trail : LOADING.resting))];
    component.appendChild(rect);
  }
  return component;
}

function combine(root, components, name, x, y) {
  const set = figma.combineAsVariants(components, root);
  set.name = name;
  set.x = x;
  set.y = y;
  try {
    set.layoutMode = "HORIZONTAL";
    set.layoutWrap = "WRAP";
    set.primaryAxisSizingMode = "FIXED";
    set.counterAxisSizingMode = "AUTO";
    set.itemSpacing = 16;
    set.paddingLeft = 0;
    set.paddingRight = 0;
    set.paddingTop = 0;
    set.paddingBottom = 0;
    let maxWidth = 620;
    if (name.indexOf("Button") === 0) maxWidth = 760;
    else if (name.indexOf("Channel row") === 0) maxWidth = 1100;
    else if (name.indexOf("Toast") === 0 || name.indexOf("Error entry") === 0) maxWidth = 700;
    else if (name.indexOf("Empty state") === 0) maxWidth = 900;
    else if (name.indexOf("Message row") === 0) maxWidth = 760;
    set.resize(maxWidth, set.height);
  } catch (error) {
    BUILD_WARNINGS.push("Variant set layout skipped for " + name + ": " + String(error));
  }
  return set;
}

function buildComponentMasters(root) {
  // Buttons: 4 kinds x 4 states.
  const buttonComponents = [];
  for (const kind of ["Primary", "Secondary", "Ghost", "Danger"]) {
    for (const state of ["Default", "Hover", "Active", "Disabled"]) {
      const component = makeButtonVariant(kind, state);
      root.appendChild(component);
      buttonComponents.push(component);
    }
  }
  const buttonSet = combine(root, buttonComponents, "Button / bracket", 80, 264);
  MASTERS.button = {};
  for (const component of buttonSet.children) {
    const match = component.name.match(/Kind=([^,]+), State=(.+)/);
    if (match) {
      MASTERS.button[match[1]] = MASTERS.button[match[1]] || {};
      MASTERS.button[match[1]][match[2]] = component;
    }
  }

  // Icon buttons.
  const iconComponents = ["Close:[x]", "Add:[+]", "Members:[members]", "Config:[config]", "Channel:[channel]"].map((entry) => {
    const parts = entry.split(":");
    const component = makeIconVariant(parts[0], parts[1]);
    root.appendChild(component);
    return component;
  });
  combine(root, iconComponents, "Icon button / bracket", 1020, 264);

  // Inputs.
  const inputComponents = ["Default", "Focus", "Disabled"].map((state) => {
    const component = makeInputVariant(state);
    root.appendChild(component);
    return component;
  });
  combine(root, inputComponents, "Text input / field", 1020, 432);
  MASTERS.input = {};
  for (const component of figma.currentPage.children) {
    if (component.name === "State=Default" && component.type === "COMPONENT") MASTERS.input.Default = component;
  }

  // Tabs.
  const tabComponents = ["Selected", "Unselected"].map((state) => {
    const component = makeTabVariant(state);
    root.appendChild(component);
    return component;
  });
  combine(root, tabComponents, "Tab / settings", 1020, 560);

  // Commune tabs and DM rows.
  const communeComponents = ["Selected", "Unselected", "Unread"].map((state) => {
    const component = makeCommuneVariant(state);
    root.appendChild(component);
    return component;
  });
  combine(root, communeComponents, "Commune tab / guild", 1020, 680);
  const dmComponents = ["Selected", "Unselected", "Unread"].map((state) => {
    const component = makeDmVariant(state);
    root.appendChild(component);
    return component;
  });
  combine(root, dmComponents, "DM row / sidebar", 1020, 800);

  // Channel rows: 4 kinds x 5 states.
  const channelComponents = [];
  for (const kind of Object.keys(CHANNEL_KINDS)) {
    for (const state of ["Default", "Hover", "Selected", "Unread", "Muted"]) {
      const component = makeChannelVariant(kind, state);
      root.appendChild(component);
      channelComponents.push(component);
    }
  }
  const channelSet = combine(root, channelComponents, "Channel row / sidebar", 80, 624);
  MASTERS.channel = {};
  for (const component of channelSet.children) {
    const match = component.name.match(/Kind=([^,]+), State=(.+)/);
    if (match) {
      MASTERS.channel[match[1]] = MASTERS.channel[match[1]] || {};
      MASTERS.channel[match[1]][match[2]] = component;
    }
  }

  // Message rows.
  addText(root, "Message row / label", "message row", { x: 80, y: 1760, size: 12, color: C.bright, weight: "bold" });
  addTbd(root, 400, 1732, "Copy TBD — sample message");
  addFrame(root, "Message row / rule", 80, 1778, 620, 1, { fill: C.border });
  const messageComponents = ["Default", "Edited", "Deleted"].map((state) => {
    const component = makeMessageVariant(state);
    root.appendChild(component);
    return component;
  });
  combine(root, messageComponents, "Message row / state", 80, 1780);

  // Member rows.
  const memberComponents = Object.keys(PRESENCE).map((presence) => {
    const component = makeMemberVariant(presence);
    root.appendChild(component);
    return component;
  });
  combine(root, memberComponents, "Member row / presence", 80, 1320);

  // Voice tiles and call bar.
  const voiceComponents = ["Speaking", "Muted", "Deafened"].map((state) => {
    const component = makeVoiceTileVariant(state);
    root.appendChild(component);
    return component;
  });
  combine(root, voiceComponents, "Voice participant tile / state", 400, 1320);
  const callComponents = ["Idle", "In call"].map((state) => {
    const component = makeCallBarVariant(state);
    root.appendChild(component);
    return component;
  });
  combine(root, callComponents, "Call control bar / state", 760, 1320);

  // Tooltip, context menu, tray, status.
  const tooltip = makeTooltip(); root.appendChild(tooltip); tooltip.x = 1020; tooltip.y = 1320;
  const context = makeContextMenu(); root.appendChild(context); context.x = 1420; context.y = 1320;
  const tray = makeTrayMenu(); root.appendChild(tray); tray.x = 1420; tray.y = 1520; MASTERS.tray = tray;
  const status = makeStatusBar(); root.appendChild(status); status.x = 80; status.y = 1704;

  // Toast and error entries.
  const toastComponents = ["Notice", "Bug", "Warning", "Security", "Policy", "Error"].map((kind) => {
    const component = makeToastVariant(kind);
    root.appendChild(component);
    return component;
  });
  combine(root, toastComponents, "Toast / alert strip", 1020, 1744);
  const errorComponents = ["Bug", "Warning", "Security", "Policy", "Error"].map((kind) => {
    const component = makeErrorVariant(kind);
    root.appendChild(component);
    return component;
  });
  combine(root, errorComponents, "Error entry / class", 80, 2000);

  // Empty states.
  const emptyComponents = ["Messages", "Channels", "Matches", "Members"].map((kind) => {
    const component = makeEmptyVariant(kind);
    root.appendChild(component);
    return component;
  });
  combine(root, emptyComponents, "Empty state / kind", 80, 2304);

  // Modal, attachment, reaction, search.
  const modal = makeModal(); root.appendChild(modal); modal.x = 1020; modal.y = 2240;
  const attachment = makeAttachmentChip(); root.appendChild(attachment); attachment.x = 80; attachment.y = 2480;
  const reaction = makeReactionChip(); root.appendChild(reaction); reaction.x = 400; reaction.y = 2480;
  const search = makeSearchHit(); root.appendChild(search); search.x = 600; search.y = 2480;

  // Loading icon: 8 states.
  const loadingComponents = [];
  for (let index = 0; index < 8; index++) {
    const component = makeLoadingIconVariant(index);
    root.appendChild(component);
    loadingComponents.push(component);
  }
  combine(root, loadingComponents, "Loading icon / 3x3", 1020, 2560);

  // Composer as a component.
  const composer = figma.createComponent();
  composer.name = "Composer / message";
  composer.resize(600, 84);
  composer.layoutMode = "VERTICAL";
  composer.primaryAxisSizingMode = "FIXED";
  composer.counterAxisSizingMode = "FIXED";
  composer.paddingLeft = 12;
  composer.paddingRight = 12;
  composer.paddingTop = 6;
  composer.paddingBottom = 6;
  composer.itemSpacing = 4;
  composer.counterAxisAlignItems = "MIN";
  composer.fills = [solid(C.background)];
  composer.strokes = [solid(C.border)];
  composer.strokeWeight = 1;
  composer.strokeAlign = "INSIDE";
  const prompt = addAuto(composer, "Prompt row", "HORIZONTAL", { gap: 6, pad: 0, align: "CENTER", stretch: true });
  addText(prompt, "Prompt", ">", { size: 15, color: C.accent, weight: "bold" });
  addField(prompt, "Message field", 500, 42, "message", { color: C.muted });
  addBracketButton(prompt, "[ send ]", { fill: C.selection_background, color: C.selection_foreground, size: 12 });
  addText(composer, "Helper", "enter: send   shift+enter: newline", { size: TYPE.micro, color: C.faint });
  composer.x = 400; composer.y = 432;
  root.appendChild(composer);
  MASTERS.composer = composer;
}

// ---------------------------------------------------------------------------
// Screen helpers
// ---------------------------------------------------------------------------

function addGuildTab(parent, label, selected, unread) {
  const tab = addAuto(parent, "Commune tab / " + label, "HORIZONTAL", {
    gap: 0, padX: 5, padY: 2, align: "CENTER",
    fill: selected ? C.accent_dim : null
  });
  addText(tab, "Label", label + (unread ? " (" + unread + ")" : ""), {
    size: TYPE.button,
    color: selected || unread ? C.bright : C.text
  });
  return tab;
}

function addChannelRow(parent, kind, state, name, unread) {
  const row = addAuto(parent, "Channel row / " + kind + " / " + name, "HORIZONTAL", {
    w: 200, h: 22, gap: 0, padX: 6, padY: 0, align: "CENTER",
    primary: "FIXED", counter: "FIXED",
    fill: state === "Selected" ? C.selection_background : (state === "Hover" ? C.hover : null),
    stretch: true
  });
  let color = C.muted;
  if (state === "Selected") color = C.selection_foreground;
  else if (state === "Unread") color = C.bright;
  else if (state === "Muted") color = C.faint;
  const suffix = state === "Muted" ? " [m]" : "";
  addText(row, "Label", CHANNEL_KINDS[kind].glyph + " " + name + suffix, { size: TYPE.button, color });
  if (unread) {
    addSpacer(row);
    addText(row, "Unread count", "[" + unread + "]", {
      size: TYPE.status, color: state === "Selected" ? C.selection_foreground : C.yellow
    });
  }
  return row;
}

function addDmRow(parent, name, selected, unread) {
  const row = addAuto(parent, "DM row / " + name, "HORIZONTAL", {
    w: 200, h: 22, gap: 0, padX: 6, padY: 0, align: "CENTER",
    primary: "FIXED", counter: "FIXED",
    fill: selected ? C.selection_background : null,
    stretch: true
  });
  addText(row, "Label", "* dm @" + name, {
    size: TYPE.button,
    color: selected ? C.selection_foreground : (unread ? C.bright : C.muted)
  });
  if (unread) {
    addSpacer(row);
    addText(row, "Unread count", "[" + unread + "]", {
      size: TYPE.status, color: selected ? C.selection_foreground : C.yellow
    });
  }
  return row;
}

function addMemberRow(parent, name, presence, you) {
  const data = PRESENCE[presence];
  const row = addAuto(parent, "Member row / " + name, "HORIZONTAL", {
    w: 170, h: 22, gap: 4, pad: 0, align: "CENTER",
    primary: "FIXED", counter: "FIXED", stretch: true
  });
  addText(row, "Presence glyph", data.glyph, { size: TYPE.ui12, color: data.color });
  addText(row, "Name", name + (you ? " (you)" : ""), {
    size: TYPE.ui12, color: presence === "Offline" ? C.faint : C.text
  });
  return row;
}

function addDayRule(parent, day) {
  const row = addAuto(parent, "Day rule / " + day, "HORIZONTAL", {
    gap: 6, pad: 0, align: "CENTER", stretch: true
  });
  addHRule(row, C.border);
  addText(row, "Day", day, { size: TYPE.small, color: C.faint });
  addHRule(row, C.border);
  return row;
}

function addNewMessagesRule(parent) {
  const row = addAuto(parent, "New messages rule", "HORIZONTAL", {
    gap: 6, pad: 0, align: "CENTER", stretch: true
  });
  addText(row, "Label", "new messages", { size: TYPE.small, color: C.yellow });
  const line = addHRule(row, C.yellow);
  line.fills = [solid(C.yellow)];
  return row;
}

function addMessage(parent, opts) {
  const row = addAuto(parent, "Message / " + opts.author + " / " + opts.time, "HORIZONTAL", {
    gap: 6, pad: 0, align: "MIN", stretch: true
  });
  row.counterAxisAlignItems = "MIN";
  addAvatar(row, opts.author, opts.color || PALETTES.phosphor.authors[1], opts.presence || "Online");
  const content = addAuto(row, "Message content", "VERTICAL", {
    gap: 2, pad: 0, align: "MIN", grow: 1, stretch: true
  });
  const head = addAuto(content, "Message head", "HORIZONTAL", {
    gap: 5, pad: 0, align: "CENTER", stretch: true
  });
  addText(head, "Author", opts.author, {
    size: TYPE.body, color: opts.color || PALETTES.phosphor.authors[1], weight: "bold"
  });
  if (opts.edited) addText(head, "Edited", "[edited]", { size: TYPE.small, color: C.faint });
  if (opts.mention) addText(head, "Mention", "[mention]", { size: TYPE.small, color: C.yellow });
  addSpacer(head);
  addText(head, "Time", opts.time, { size: TYPE.small, color: C.muted });
  if (opts.reply) {
    addText(content, "Reply context", "| re <" + opts.reply.author + ">: " + opts.reply.text, {
      size: TYPE.small, color: C.muted, width: 690
    });
  }
  if (opts.deleted) {
    addText(content, "Body", "[message deleted]", { size: TYPE.body, color: C.faint, italic: true, width: 690 });
  } else {
    addText(content, "Body", opts.body, { size: TYPE.body, color: C.text, width: 690 });
  }
  if (opts.file) {
    addText(content, "Attachment", "[file: " + opts.file + "]", { size: TYPE.small, color: C.cyan });
  }
  if (opts.reactions) {
    addText(content, "Reactions", opts.reactions, { size: TYPE.small, color: C.bright });
  }
  return row;
}

function makeShell(host, name, x, y, opts) {
  opts = opts || {};
  const w = opts.w || 1180;
  const h = opts.h || 760;
  const composerHeight = opts.composer === false ? 0 : (opts.composerHeight || 84);
  const showGuilds = opts.guildTabs !== false;
  const bodyTop = showGuilds ? 64 : 34;
  const statusHeight = 22;
  const bodyHeight = h - bodyTop - composerHeight - statusHeight;
  const root = addFrame(host, name, x, y, w, h, { fill: C.background });
  root.clipsContent = true;
  try {
    root.layoutGrids = [{ pattern: "GRID", sectionSize: 8, visible: true, color: { r: 1, g: 1, b: 1, a: 0.035 } }];
  } catch (error) {}

  // Top bar.
  const top = addAuto(root, "Top bar", "HORIZONTAL", {
    w, h: 34, padX: 10, padY: 5, gap: 6, align: "CENTER",
    primary: "FIXED", counter: "FIXED",
    fill: C.panel, stroke: C.border
  });
  top.x = 0; top.y = 0;
  addText(top, "Brand", "ovvc", { size: 15, color: C.accent, weight: "bold" });
  addText(top, "Brand separator", "//", { size: TYPE.status, color: C.faint });
  if (opts.reconnect) addMiniSpinner(top);
  addText(top, "Daemon state", opts.daemonState || "daemon:online", {
    size: TYPE.ui12, color: opts.daemonState === "daemon:offline" ? C.red : C.green
  });
  addSpacer(top);
  addText(top, "Find label", "find:", { size: TYPE.ui12, color: C.muted });
  addField(top, "Search field", 420, 22, opts.search || "...", { color: C.muted, size: TYPE.mono });
  addBracketButton(top, "[members]", { color: C.text, size: TYPE.button, fill: opts.membersOpen ? C.accent_dim : null });
  addBracketButton(top, "[config]", { color: C.text, size: TYPE.button });

  // Guild tabs.
  let guild = null;
  if (showGuilds) {
    guild = addAuto(root, "Guild tabs", "HORIZONTAL", {
      w, h: 30, padX: 10, padY: 4, gap: 4, align: "CENTER",
      primary: "FIXED", counter: "FIXED",
      fill: C.background, stroke: C.border
    });
    guild.x = 0; guild.y = 34;
    addGuildTab(guild, "[1] late night devs", true, 0);
    addGuildTab(guild, "[2] studio", false, 3);
    addGuildTab(guild, "[3] field notes", false, 0);
    addBracketButton(guild, "[+]", { color: C.muted, size: TYPE.button });
    addBracketButton(guild, "[join]", { color: C.muted, size: TYPE.button });
  }

  // Body: responsive horizontal auto layout with fixed side rails.
  const body = addAuto(root, "Body / responsive", "HORIZONTAL", {
    w, h: bodyHeight, gap: 0, pad: 0, align: "MIN",
    primary: "FIXED", counter: "FIXED"
  });
  body.x = 0; body.y = bodyTop;
  const sidebarWidth = opts.sidebar === false ? 0 : 216;
  const memberWidth = opts.members === false ? 0 : 186;
  const centralWidth = w - sidebarWidth - memberWidth;

  let sidebar = null;
  if (sidebarWidth > 0) {
    sidebar = addAuto(body, "Sidebar / channels", "VERTICAL", {
      w: sidebarWidth, h: bodyHeight, padX: 8, padY: 6, gap: 2, align: "MIN",
      primary: "FIXED", counter: "FIXED",
      fill: C.panel, stroke: C.border
    });
    sidebar.layoutAlign = "STRETCH";
  }

  const central = addAuto(body, "Central / transcript", "VERTICAL", {
    w: centralWidth, h: bodyHeight, padX: 12, padY: 6, gap: 0, align: "MIN",
    primary: "FIXED", counter: "FIXED",
    fill: C.chat, stroke: C.border
  });
  central.layoutGrow = 1;
  central.layoutAlign = "STRETCH";

  let member = null;
  if (opts.members !== false) {
    member = addAuto(body, "Member panel", "VERTICAL", {
      w: memberWidth, h: bodyHeight, padX: 8, padY: 6, gap: 2, align: "MIN",
      primary: "FIXED", counter: "FIXED",
      fill: C.panel, stroke: C.border
    });
    member.layoutAlign = "STRETCH";
  }

  // Sidebar content.
  if (sidebar) {
    addText(sidebar, "Sidebar heading", opts.sidebarHeading || "-- late night devs --", {
      size: TYPE.small, color: C.muted
    });
    const actions = addAuto(sidebar, "Sidebar actions", "HORIZONTAL", { gap: 4, pad: 0, align: "CENTER", stretch: true });
    addBracketButton(actions, "[invite]", { color: C.muted, size: TYPE.status });
    addBracketButton(actions, "[join]", { color: C.muted, size: TYPE.status });
    addSectionHeader(sidebar, "direct messages");
    addDmRow(sidebar, opts.dm || "ada", true, 0);
    const channelList = opts.channels || [
      ["Text", "Default", "general", 0],
      ["Announcement", "Unread", "announcements", 2],
      ["Voice", "Default", "standup", 0],
      ["Forum", "Muted", "forum", 0]
    ];
    if (channelList.length > 0) {
      addSectionHeader(sidebar, "channels");
      for (const entry of channelList) addChannelRow(sidebar, entry[0], entry[1], entry[2], entry[3]);
      addSectionHeader(sidebar, "projects");
      addChannelRow(sidebar, "Text", "Default", "build", 0);
      const addActions = addAuto(sidebar, "Add actions", "HORIZONTAL", { gap: 4, pad: 0, align: "CENTER", wrap: true, stretch: true });
      addBracketButton(addActions, "[+ channel]", { color: C.muted, size: TYPE.status });
      addBracketButton(addActions, "[ + category ]", { color: C.muted, size: TYPE.status });
    }
    addSpacer(sidebar);
    addText(sidebar, "Presence", opts.presenceLabel || "* online", { size: TYPE.status, color: opts.presenceColor || C.green });
    addText(sidebar, "Identity", "@Conleth", { size: TYPE.ui12, color: C.bright });
  }

  // Central content.
  const channelSlug = opts.channel || "# general";
  const header = addAuto(central, "Channel header", "HORIZONTAL", {
    gap: 5, pad: 0, align: "CENTER", stretch: true
  });
  addText(header, "Channel name", channelSlug, { size: TYPE.ui14, color: C.bright, weight: "bold" });
  addText(header, "Online count", opts.onlineCount || "// 3 online", { size: TYPE.status, color: C.muted });
  addSpacer(header);
  if (opts.unread !== false) addText(header, "Unread", opts.unreadLabel || "[2 unread]", { size: TYPE.status, color: C.yellow });
  addBracketButton(header, "[channel]", { color: C.muted, size: TYPE.status });
  addHRule(central, C.border);

  const transcript = addAuto(central, "Transcript", "VERTICAL", {
    h: 1, gap: 0, pad: 0, align: "MIN",
    primary: "FIXED", counter: "FIXED", clip: true, grow: 1, stretch: true
  });
  transcript.layoutGrow = 1;
  transcript.layoutAlign = "STRETCH";
  addSpacer(transcript);
  if (opts.day !== false) addDayRule(transcript, opts.day || "2026-11-16");
  if (opts.messages) {
    for (const message of opts.messages) addMessage(transcript, message);
  }
  if (opts.newMessages) addNewMessagesRule(transcript);

  // Member panel content.
  if (member) {
    addText(member, "Member heading", opts.memberHeading || "members 3", { size: TYPE.status, color: C.muted });
    const members = opts.membersList || [
      ["Conleth", "Online", true],
      ["Ada", "Online", false],
      ["Grace", "Away", false]
    ];
    for (const entry of members) addMemberRow(member, entry[0], entry[1], entry[2]);
  }

  // Composer.
  let composer = null;
  if (composerHeight > 0) {
    composer = addFrame(root, "Composer", 0, h - statusHeight - composerHeight, w, composerHeight, {
      fill: C.background, stroke: C.border
    });
    const inner = addAuto(composer, "Composer / inner", "VERTICAL", {
      w, h: composerHeight, padX: 12, padY: 6, gap: 2, align: "MIN",
      primary: "FIXED", counter: "FIXED"
    });
    inner.x = 0; inner.y = 0;
    if (opts.typing) addText(inner, "Typing", "-- Ada is typing", { size: TYPE.status, color: C.muted });
    if (opts.replyLine) addText(inner, "Reply line", opts.replyLine, { size: TYPE.status, color: C.muted });
    if (opts.editLine) addText(inner, "Edit line", opts.editLine, { size: TYPE.status, color: C.yellow });
    if (opts.pending) {
      const pending = addAuto(inner, "Pending send", "HORIZONTAL", { gap: 6, pad: 0, align: "CENTER" });
      addMiniSpinner(pending);
      addText(pending, "Pending text", opts.pending, { size: TYPE.status, color: C.muted });
    }
    if (opts.staged) {
      addText(inner, "Staged file", opts.staged, { size: TYPE.status, color: C.cyan });
    }
    const prompt = addAuto(inner, "Prompt row", "HORIZONTAL", {
      gap: 6, pad: 0, align: "CENTER", stretch: true
    });
    addText(prompt, "Prompt", ">", { size: 15, color: C.accent, weight: "bold" });
    addField(prompt, "Message field", w - 140, 42, opts.placeholder || "message", { color: C.muted });
    addBracketButton(prompt, "[ send ]", { fill: C.selection_background, color: C.selection_foreground, size: TYPE.ui12 });
    addText(inner, "Composer helper", "enter: send   shift+enter: newline", { size: TYPE.micro, color: C.faint });
  }

  // Status bar.
  const status = addAuto(root, "Status bar", "HORIZONTAL", {
    w, h: 22, padX: 10, padY: 2, gap: 6, align: "CENTER",
    primary: "FIXED", counter: "FIXED",
    fill: C.panel, stroke: C.border
  });
  status.x = 0; status.y = h - 22;
  addText(status, "Net", opts.net || "net:online", {
    size: TYPE.status, color: opts.net === "net:offline" ? C.red : C.green
  });
  if (opts.connectPending) addMiniSpinner(status);
  if (opts.net !== "net:offline") {
    addText(status, "Separator 1", "|", { size: TYPE.status, color: C.border });
    addText(status, "Peers", "2 peers", { size: TYPE.status, color: C.muted });
  }
  addText(status, "Separator 2", "|", { size: TYPE.status, color: C.border });
  addText(status, "Commune", opts.communeLabel || "commune:late night devs", { size: TYPE.status, color: C.muted });
  addText(status, "Separator 3", "|", { size: TYPE.status, color: C.border });
  addText(status, "Channel", opts.statusChannel || channelSlug, { size: TYPE.status, color: C.muted });
  addSpacer(status);
  addText(status, "Identity", "@Conleth", { size: TYPE.status, color: C.faint });
  addText(status, "Separator 4", "|", { size: TYPE.status, color: C.border });
  addText(status, "Daemon", "daemon " + VERSION, { size: TYPE.status, color: C.faint });

  return { root, top, guild, body, sidebar, central, member, composer, status, w, h, bodyHeight, centralWidth };
}

function addWindow(root, title, x, y, w, h) {
  const win = addFrame(root, "Window / " + title, x, y, w, h, {
    fill: C.panel, stroke: C.border
  });
  addText(win, "Window title", "-- " + title + " --", { x: 12, y: 9, size: TYPE.ui14, color: C.bright });
  addText(win, "Window close", "[x]", { x: w - 30, y: 10, size: TYPE.status, color: C.muted });
  addFrame(win, "Window rule", 12, 32, w - 24, 1, { fill: C.border });
  return win;
}

function addThemePicker(parent, width, x, y) {
  const block = addAuto(parent, "Theme picker block", "VERTICAL", {
    w: width || 360, gap: 4, pad: 0, align: "MIN"
  });
  if (!isAutoLayout(parent)) {
    block.x = x || 0;
    block.y = y || 0;
  }
  const row = addAuto(block, "Theme picker", "HORIZONTAL", {
    w: width || 360, gap: 4, pad: 0, align: "CENTER", wrap: true
  });
  ["Phosphor", "Amber", "Ice", "Paper"].forEach((label, index) => {
    addBracketButton(row, "[ " + label + " ]", {
      fill: index === 0 ? C.selection_background : null,
      color: index === 0 ? C.selection_foreground : C.text,
      size: TYPE.status
    });
  });
  addText(block, "Theme description", "Green phosphor on black, the original palette", {
    size: TYPE.micro, color: C.muted, width: width || 360
  });
  addText(block, "Theme saved", "saved to {path}", {
    size: TYPE.micro, color: C.faint, width: width || 360
  });
  return block;
}

function addSettingsWindow(shell, opts) {
  opts = opts || {};
  const win = addWindow(shell.root, opts.title || "config", 320, 120, 540, 520);
  const body = addAuto(win, "Settings content", "VERTICAL", {
    w: 516, h: 466, gap: 6, pad: 0, align: "MIN",
    primary: "FIXED", counter: "FIXED"
  });
  body.x = 12; body.y = 42;
  const tabs = addAuto(body, "Settings tabs", "HORIZONTAL", { gap: 3, pad: 0, align: "CENTER", wrap: true });
  ["profile", "notifications", "appearance", "policy", "network", "about"].forEach((tab, index) => {
    addBracketButton(tabs, "[" + tab + "]", {
      fill: index === 0 ? C.selection_background : null,
      color: index === 0 ? C.selection_foreground : C.muted,
      size: TYPE.status
    });
  });
  addHRule(body, C.border);
  addText(body, "Display name label", "display name", { size: TYPE.ui12, color: C.muted });
  addField(body, "Display name field", 240, 24, opts.displayName || "Conleth", { color: C.text });
  addBracketButton(body, "[ save name ]", { fill: C.selection_background, color: C.selection_foreground, size: TYPE.ui12 });
  addText(body, "Display name note", "the display name is per commune and is signed into the log", {
    size: TYPE.micro, color: C.faint, width: 480
  });
  addText(body, "Presence label", "presence", { size: TYPE.ui12, color: C.muted });
  const presenceRow = addAuto(body, "Presence picker", "HORIZONTAL", { gap: 4, pad: 0, align: "CENTER", wrap: true });
  Object.keys(PRESENCE).forEach((presence, index) => {
    addBracketButton(presenceRow, (index === 0 ? "* " : "  ") + PRESENCE[presence].label, {
      color: PRESENCE[presence].color, size: TYPE.status
    });
  });
  addText(body, "Identity", "identity 01234567", { size: TYPE.micro, color: C.faint });
  addText(body, "Public key", "public key 12D3Koo...", { size: TYPE.micro, color: C.faint });
  return { win, body };
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

async function buildCover(host) {
  const root = addPageRoot(host, COVER_PAGE, 1440, 1000, C.background);
  addText(root, "Cover / accent bar", "=".repeat(96), { x: 80, y: 64, size: 16, color: C.accent });
  addText(root, "Cover / brand", "ovvc", { x: 80, y: 120, size: 96, color: C.accent, weight: "bold" });
  addText(root, "Cover / tagline", "a terminal for peers", {
    x: 84, y: 236, size: 24, color: C.text, font: "sans"
  });
  addText(root, "Cover / meta", "version " + VERSION + "  ·  " + BUILD_DATE + "  ·  branch main", {
    x: 84, y: 276, size: 12, color: C.muted, font: "sans"
  });
  addText(root, "Cover / description",
    "Peer-to-peer communes with a signed append-only log, a sharded durable plane and a phosphor terminal client. This file is a design source, not a replacement for the running GUI.",
    { x: 84, y: 312, width: 820, size: 15, color: C.text, font: "sans" });
  addFrame(root, "Cover / rule", 80, 410, 1280, 1, { fill: C.border });

  // Constraint cards.
  const constraints = [
    ["monospace", "Every text style requests Monospace. The egui default face is Hack."],
    ["reverse video", "Selected rows use selection_background with selection_foreground."],
    ["brackets", "Controls read as bracketed text: [ send ], [ config ], [ leave call ]."],
    ["phosphor", "Green on black by default; Amber, Ice and Paper are built-in presets."],
    ["1 px", "Hairline borders and rules. No shadows, no glows, no rounded cards."]
  ];
  constraints.forEach((item, index) => {
    const x = 80 + index * 256;
    addFrame(root, "Cover / constraint card " + index, x, 440, 240, 104, {
      fill: C.panel, stroke: C.border
    });
    addText(root, "Cover / constraint title " + index, item[0], { x: x + 12, y: 454, size: 15, color: C.accent, weight: "bold" });
    addText(root, "Cover / constraint body " + index, item[1], {
      x: x + 12, y: 480, width: 216, size: 10, color: C.text
    });
  });

  addText(root, "Cover / palette title", "Phosphor palette", { x: 80, y: 584, size: 18, color: C.bright, weight: "bold" });
  let swatchX = 80, swatchY = 618;
  for (let i = 0; i < COLOR_FIELDS.length; i++) {
    const field = COLOR_FIELDS[i];
    const hex = C[field];
    const x = swatchX + (i % 7) * 176;
    const y = swatchY + Math.floor(i / 7) * 58;
    const swatch = addFrame(root, "Cover / swatch " + field, x, y, 40, 40, {
      fill: hex, stroke: C.border
    });
    await applyPaintStyle(swatch, "phosphor." + field);
    addText(root, "Cover / swatch label " + field, field, { x: x + 48, y: y + 2, size: 10, color: C.text });
    addText(root, "Cover / swatch hex " + field, hex, { x: x + 48, y: y + 18, size: 10, color: C.muted });
  }

  addFrame(root, "Cover / footer rule", 80, 860, 1280, 1, { fill: C.border });
  addText(root, "Cover / editable note",
    "All text is live and editable. Copy marked “Copy TBD” is a placeholder. Source: crates/ovvc-theme, crates/ovvc-gui and crates/ovvc-daemon.",
    { x: 80, y: 880, width: 1100, size: 12, color: C.muted, font: "sans" });
  addText(root, "Cover / page index",
    "00 Cover  ·  01 Tokens  ·  02 Components  ·  03 Screens  ·  04 Voice and topology  ·  05 Loading and motion  ·  06 Copy inventory and handoff",
    { x: 80, y: 920, width: 1240, size: 10, color: C.faint });
  return root;
}

async function buildTokens(host) {
  const width = 1800;
  const root = addPageRoot(host, PAGE_NAMES[1], width, 1700, C.background);
  addPageHeader(root, PAGE_NAMES[1], "Exact colours, type, spacing, radii, strokes, layout constants and the four built-in presets. Each swatch is bound to a named paint style; each type specimen is bound to a named text style.", width);
  const columnWidth = 390;
  for (let i = 0; i < 4; i++) {
    const key = ["phosphor", "amber", "ice", "paper"][i];
    await addThemeColumn(root, key, 80 + i * 432, 208, columnWidth);
  }

  addSectionTitle(root, "Type scale", 80, 980, "All styles request Monospace. Sizes come from Fonts in ovvc-theme; 10, 11, 12, 13, 14, 15, 22 and 26 are hardcoded call-site sizes in the GUI.", 760);
  const specimens = [
    ["display-26", "ovvc", 26],
    ["title-22", "a terminal for peers", 22],
    ["heading", "Heading 16 · channel header", 16],
    ["body-strong", "Body strong 14.5 · author name", 14.5],
    ["body", "Body 14.5 · message text", 14.5],
    ["monospace", "Monospace 14 · code and transcript", 14],
    ["button", "Button 13 · [ send ]", 13],
    ["small", "Small 11.5 · metadata", 11.5],
    ["status", "Status 11 · net:online", 11],
    ["micro", "Micro 10 · audio: backend=pipewire", 10]
  ];
  let specY = 1050;
  for (const spec of specimens) {
    const node = addText(root, "Type specimen / " + spec[0], spec[1], {
      x: 80, y: specY, size: spec[2], color: C.text
    });
    await applyTextStyle(node, spec[0]);
    addText(root, "Type specimen meta / " + spec[0], spec[0] + " · " + spec[2] + " px", {
      x: 620, y: specY + 3, size: 10, color: C.muted
    });
    specY += 38;
  }

  addSectionTitle(root, "Spacing, radii and strokes", 1020, 980, "The theme sets 6 × 3 item spacing, 5 × 2 button padding and 20 × 18 interact size. Every radius is zero except the loading cells.", 700);
  let cursor = 1050;
  addText(root, "Spacing title", "spacing (px)", { x: 1020, y: cursor, size: 12, color: C.bright, weight: "bold" });
  cursor += 24;
  [2, 3, 4, 5, 6, 8, 10, 12, 16, 24, 40].forEach((value) => {
    addFrame(root, "Spacing bar / " + value, 1020, cursor + 5, value * 10, 10, { fill: C.accent_dim, stroke: C.border });
    addText(root, "Spacing label / " + value, String(value), { x: 1020 + value * 10 + 8, y: cursor + 1, size: 10, color: C.muted });
    cursor += 22;
  });
  cursor += 10;
  addText(root, "Radii title", "radii", { x: 1020, y: cursor, size: 12, color: C.bright, weight: "bold" });
  cursor += 24;
  [0, 1, 2, 4].forEach((value, index) => {
    const box = addFrame(root, "Radius specimen / " + value, 1020 + index * 100, cursor, 56, 56, {
      fill: C.input, stroke: C.border
    });
    box.cornerRadius = value;
    addText(root, "Radius label / " + value, value + " px", { x: 1020 + index * 100, y: cursor + 62, size: 10, color: C.muted });
  });
  cursor += 100;
  addText(root, "Strokes title", "strokes", { x: 1020, y: cursor, size: 12, color: C.bright, weight: "bold" });
  cursor += 24;
  addFrame(root, "Stroke specimen", 1020, cursor, 320, 1, { fill: C.border });
  addText(root, "Stroke label", "1 px border / divider / underline / strikethrough", {
    x: 1020, y: cursor + 10, size: 10, color: C.muted
  });
  cursor += 50;
  addText(root, "Effects title", "effects", { x: 1020, y: cursor, size: 12, color: C.bright, weight: "bold" });
  cursor += 24;
  addText(root, "Effects body", "none. window_shadow and popup_shadow are NONE; no glow is used.", {
    x: 1020, y: cursor, width: 600, size: 10, color: C.muted
  });

  addText(root, "Tray colour title", "tray icon (hardcoded, not a theme colour)", {
    x: 80, y: 1520, size: 12, color: C.bright, weight: "bold"
  });
  const traySwatch = addFrame(root, "Tray swatch", 80, 1544, 24, 24, {
    fill: "#39ff14", stroke: C.border
  });
  await applyPaintStyle(traySwatch, "tray.neonGreen");
  addText(root, "Tray colour text", "#39ff14  ·  the daemon embeds this 16 × 16 3×3 grid, separate from the Phosphor accent #5cff8a", {
    x: 114, y: 1548, width: 900, size: 10, color: C.muted
  });
  addFrame(root, "Tokens / footer rule", 80, 1610, 1640, 1, { fill: C.border });
  addText(root, "Tokens / footer",
    "Default theme: Phosphor. Change it in config > appearance, with `ovvc theme <preset>`, by `client.theme`, `client.theme_file`, or by editing ~/.config/ovvc/theme.toml. Choosing a preset in the GUI writes only `preset = \"...\"`.",
    { x: 80, y: 1630, width: 1640, size: 11, color: C.muted });
  return root;
}

async function buildComponents(host) {
  const width = 1800;
  const root = addPageRoot(host, PAGE_NAMES[2], width, 3800, C.background);
  addPageHeader(root, PAGE_NAMES[2], "Component masters and variants built from the theme. Most are auto layout. Text stays live. The danger button, voice tile and call-control bar are marked extensions where the current GUI uses a different arrangement.", width);
  addSectionTitle(root, "Buttons", 80, 184, "4 kinds × 4 states. Primary uses selection_background/selection_foreground. Danger is a design-system extension: the current GUI uses red for alerts, not a danger button.", 800);
  addSectionTitle(root, "Icon buttons and inputs", 1020, 184, "Bracket icon buttons, text input states and the composer.", 700);
  buildComponentMasters(root);

  addSectionTitle(root, "Channel rows", 80, 544, "4 channel kinds × 5 states. Selected rows are reverse video. Unread counts are yellow. Muted rows add [m] and use faint.", 900);
  addSectionTitle(root, "Member and voice", 80, 1240, "Member rows use the presence glyphs * ~ ! -. The voice tile and call bar are extensions for the star topology; the current GUI renders roster rows and inline flag buttons.", 900);
  addSectionTitle(root, "Menus, dialogs and status", 1020, 1240, "Tooltip, context menu, tray menu, status bar, toast, modal and error entries. No corner radius, no shadow, 1 px border.", 700);
  addSectionTitle(root, "Empty, attachment and loading", 80, 2240, "Empty states, attachment and reaction chips, search hit, and the 3×3 loader in eight states. The loader is shapes only.", 900);
  addTbd(root, 80, 1464, "Extension — no current tile");
  addTbd(root, 760, 1464, "Extension — inline buttons");
  addTbd(root, 1600, 2000, "Copy TBD — sample alerts");
  return root;
}

async function buildScreens(host) {
  const width = 3900;
  const root = addPageRoot(host, PAGE_NAMES[3], width, 3600, C.background);
  addPageHeader(root, PAGE_NAMES[3], "Screens at the real default window size 1180 × 760. Labels and layout proportions come from the current egui source. Message bodies, names and file sizes are sample content, not product copy. Tags mark extensions and placeholders.", width);
  const positions = [
    [80, 232], [1320, 232], [2560, 232],
    [80, 1088], [1320, 1088], [2560, 1088],
    [80, 1952], [1320, 1952], [2560, 1952],
    [80, 2808], [1320, 2808], [2560, 2808]
  ];
  const labels = [
    "01 Main chat / commune", "02 Direct messages", "03 Voice channel call with two participants",
    "04 Settings / config", "05 First-run / identity setup", "06 Invite dialog",
    "07 Search", "08 Attachment / file view", "09 Error log / diagnostics",
    "10 Theme picker", "11 Tray menu", "12 Empty state / onboarding"
  ];
  labels.forEach((label, index) => {
    addText(root, "Screen label / " + label, label, {
      x: positions[index][0], y: positions[index][1] - 30, size: 16, color: C.bright, weight: "bold"
    });
  });

  // 01 Main chat.
  let shell = makeShell(root, "Screen / 01 Main chat", positions[0][0], positions[0][1], {
    messages: [
      { author: "Ada", color: PALETTES.phosphor.authors[1], time: "21:04", body: "the loader is eight frames, 140 ms each. it reads the palette on every frame.", presence: "Online" },
      { author: "Conleth", color: C.accent, time: "21:06", body: "theme is written to theme.toml, so the next launch starts in the same one.", presence: "Online", edited: true },
      { author: "Grace", color: PALETTES.phosphor.authors[2], time: "21:08", body: "voice panel says mesh until the star hub exists. good.", presence: "Away", mention: true, reactions: "[+1 3]  [:joy: 1]" }
    ],
    typing: true,
    composerHeight: 104
  });
  addTbd(shell.root, 80, 600, "Sample message copy");

  // 02 DMs.
  shell = makeShell(root, "Screen / 02 Direct messages", positions[1][0], positions[1][1], {
    sidebarHeading: "-- dm @ada --",
    channel: "dm:ada",
    communeLabel: "dm:ada",
    statusChannel: "channel:-",
    onlineCount: "// 2 online",
    unread: false,
    memberHeading: "direct message",
    membersList: [["Conleth", "Online", true], ["Ada", "Online", false]],
    channels: [],
    messages: [
      { author: "Ada", color: PALETTES.phosphor.authors[1], time: "19:40", body: "the direct message has no channel yet on first open; retry, or pick another commune.", presence: "Online" },
      { author: "Conleth", color: C.accent, time: "19:41", body: "pick a commune is a different empty state. this one is the two-person guild.", presence: "Online" }
    ]
  });

  // 03 Voice call.
  shell = makeShell(root, "Screen / 03 Voice channel call", positions[2][0], positions[2][1], {
    channel: "~ standup",
    members: true,
    messages: [],
    statusChannel: "~ standup",
    onlineCount: "// 2 online",
    unread: false
  });
  const voicePanel = shell.central;
  const voiceTranscript = voicePanel.findOne((node) => node.name === "Transcript");
  if (voiceTranscript) voiceTranscript.remove();
  addText(voicePanel, "Voice join state", "[ leave call ]  [ mute: on ]  [ deafen: off ]  [ ptt: off ]", {
    size: TYPE.status, color: C.bright, width: 700
  });
  addText(voicePanel, "Voice prompt", "push-to-talk is on: hold F8 to transmit", {
    size: TYPE.micro, color: C.faint, width: 700
  });
  addText(voicePanel, "Voice capacity", "2/6  mesh  master Ada  backup Grace", {
    size: TYPE.status, color: C.muted, width: 700
  });
  addText(voicePanel, "Voice audio", "audio: backend=pipewire  peers=2  latency=20ms  xruns=0", {
    size: TYPE.micro, color: C.faint, width: 700
  });
  addText(voicePanel, "Voice link", "link: webrtc  rtt=35ms  lost=0  direct", {
    size: TYPE.micro, color: C.green, width: 700
  });
  addText(voicePanel, "Voice e2ee", "e2ee: active  epoch=1", {
    size: TYPE.micro, color: C.green, width: 700
  });
  addSectionHeader(voicePanel, "members");
  addText(voicePanel, "Voice member 1", "[spk] [master]              Ada", { size: TYPE.body, color: C.bright });
  addText(voicePanel, "Voice member 2", "[mute] [backup]             Grace", { size: TYPE.body, color: C.text });
  addTbd(shell.root, 80, 600, "Extension — tiles not in GUI");

  // 04 Settings.
  shell = makeShell(root, "Screen / 04 Settings", positions[3][0], positions[3][1], { composer: false });
  addSettingsWindow(shell);

  // 05 First run.
  shell = makeShell(root, "Screen / 05 First run", positions[4][0], positions[4][1], {
    composer: false, members: false, guildTabs: false, sidebar: false,
    communeLabel: "commune:-", statusChannel: "channel:-", unread: false
  });
  const wizard = addWindow(shell.root, "getting started", 330, 120, 520, 480);
  addText(wizard, "Wizard brand", "ovvc", { x: 16, y: 48, size: 22, color: C.accent, weight: "bold" });
  addText(wizard, "Wizard tagline", "a terminal for peers", { x: 18, y: 78, size: TYPE.ui12, color: C.faint });
  addText(wizard, "Wizard profile label", "profile", { x: 16, y: 112, size: TYPE.status, color: C.muted });
  addFrame(wizard, "Wizard profile rule", 16, 128, 486, 1, { fill: C.border });
  addText(wizard, "Wizard display name label", "display name", { x: 18, y: 146, size: TYPE.ui12, color: C.muted });
  const wizardName = addField(wizard, "Wizard display name", 240, 24, "Conleth", { color: C.text });
  wizardName.x = 18; wizardName.y = 166;
  addText(wizard, "Wizard name note",
    "the name is stored per commune, signed into the log, and shown instead of your key",
    { x: 18, y: 202, width: 484, size: TYPE.micro, color: C.faint });
  addText(wizard, "Wizard identity", "your identity: 01234567", {
    x: 18, y: 246, width: 484, size: TYPE.micro, color: C.faint
  });
  addText(wizard, "Wizard welcome note",
    "Design note: the Welcome step also shows the theme picker with [ begin ] and [ skip ]",
    { x: 18, y: 278, width: 484, size: TYPE.micro, color: C.muted });
  addText(wizard, "Wizard actions", "[ back ]   [ next ]", { x: 18, y: 360, size: TYPE.ui12, color: C.bright });
  addText(wizard, "Wizard steps", "Steps: Welcome → Profile → Privacy → Done", { x: 18, y: 410, size: TYPE.micro, color: C.faint });
  addTbd(wizard, 18, 310, "Copy TBD — identity sample");

  // 06 Invite.
  shell = makeShell(root, "Screen / 06 Invite", positions[5][0], positions[5][1], { composer: false });
  const invite = addWindow(shell.root, "invite", 340, 150, 420, 320);
  addText(invite, "Invite code", "ovvc1...  (invite code placeholder)", {
    x: 12, y: 48, width: 396, size: TYPE.small, color: C.cyan
  });
  addText(invite, "Invite copy", "[ copy ]   [ create another ]", { x: 12, y: 96, size: TYPE.ui12, color: C.bright });
  addText(invite, "Invite note",
    "an invite contains your current peer addresses, create one, then send it out of band",
    { x: 12, y: 136, width: 396, size: TYPE.status, color: C.muted });
  addText(invite, "Invite warning",
    "no dialable address yet, so an invite would be dead on arrival: go online from settings > network first",
    { x: 12, y: 190, width: 396, size: TYPE.micro, color: C.yellow });
  addTbd(invite, 12, 270, "Copy TBD — code sample");

  // 07 Search.
  shell = makeShell(root, "Screen / 07 Search", positions[6][0], positions[6][1], {
    search: "needle",
    messages: [],
    statusChannel: "# general",
    unread: false
  });
  const searchTranscript = shell.central.findOne((node) => node.name === "Transcript");
  if (searchTranscript) searchTranscript.remove();
  addText(shell.central, "Search heading", "2 results", { size: TYPE.small, color: C.muted });
  addText(shell.central, "Search hit 1", "# general <ada>\n  the loader is eight frames, 140 ms each", {
    width: 700, size: TYPE.ui12, color: C.text
  });
  addText(shell.central, "Search hit 2", "# build <grace>\n  clear it to read the channel", {
    width: 700, size: TYPE.ui12, color: C.text
  });
  addText(shell.central, "Search hint", "change the find text, or clear it to read the channel", {
    width: 700, size: TYPE.small, color: C.faint
  });

  // 08 Attachment.
  shell = makeShell(root, "Screen / 08 Attachment", positions[7][0], positions[7][1], {
    messages: [
      { author: "Ada", color: PALETTES.phosphor.authors[1], time: "18:12", body: "sending the loader reference", presence: "Online", file: "holiday.png  1.2 MB" }
    ],
    pending: "-- sending 1 attachment --",
    staged: "[file: holiday.png  1.2 MB]  [x]",
    composerHeight: 118
  });
  const attachmentTranscript = shell.central.findOne((node) => node.name === "Transcript");
  if (attachmentTranscript) {
    const notice = addText(attachmentTranscript, "Attachment notice", "notice  fetching holiday.png...", {
      width: 700, size: TYPE.status, color: C.accent
    });
    attachmentTranscript.insertChild(0, notice);
  }
  addTbd(shell.root, 80, 585, "Extension — OS viewer");

  // 09 Diagnostics.
  shell = makeShell(root, "Screen / 09 Diagnostics", positions[8][0], positions[8][1], {
    composer: false, reconnect: true, daemonState: "daemon:offline", net: "net:offline",
    connectPending: true, statusChannel: "channel:-", unread: false,
    presenceLabel: "- offline", presenceColor: C.faint
  });
  const diagnosticsTranscript = shell.central.findOne((node) => node.name === "Transcript");
  if (diagnosticsTranscript) diagnosticsTranscript.remove();
  addText(shell.central, "Diagnostics alert", "! bug  an impossible state (log: /path/to/daemon.log)   [ dismiss ]", {
    width: 700, size: TYPE.status, color: C.red
  });
  addText(shell.central, "Diagnostics warning", "! warning  peer 3f2a went offline   [ dismiss ]", {
    width: 700, size: TYPE.status, color: C.yellow
  });
  addText(shell.central, "Diagnostics security", "! security  a signature was rejected   [ dismiss ]", {
    width: 700, size: TYPE.status, color: C.magenta
  });
  addText(shell.central, "Diagnostics policy", "! policy  the commune policy refused this action   [ dismiss ]", {
    width: 700, size: TYPE.status, color: C.cyan
  });
  addText(shell.central, "Diagnostics error", "! error  the request was refused   [ dismiss ]", {
    width: 700, size: TYPE.status, color: C.bright
  });
  addText(shell.central, "Diagnostics log", "log: /path/to/daemon.log", { width: 700, size: TYPE.micro, color: C.faint });
  addText(shell.central, "Diagnostics note",
    "No dedicated diagnostics screen exists today. The GUI keeps one alert strip, the error class, the daemon log path and the last notice; this screen shows those pieces.",
    { width: 700, size: TYPE.status, color: C.muted });
  addTbd(shell.root, 80, 690, "Copy TBD — screen not in GUI");

  // 10 Theme picker.
  shell = makeShell(root, "Screen / 10 Theme picker", positions[9][0], positions[9][1], { composer: false });
  const themeWin = addWindow(shell.root, "config", 320, 120, 540, 420);
  addText(themeWin, "Theme tabs", "[profile] [notifications] [appearance] [policy] [network] [about]", {
    x: 12, y: 44, size: TYPE.status, color: C.muted
  });
  addText(themeWin, "Theme member panel", "[x] member panel", { x: 12, y: 72, size: TYPE.ui12, color: C.text });
  addText(themeWin, "Theme label", "theme", { x: 12, y: 112, size: TYPE.status, color: C.muted });
  addFrame(themeWin, "Theme rule", 12, 128, 500, 1, { fill: C.border });
  addThemePicker(themeWin, 500, 12, 140);
  addText(themeWin, "Theme aesthetic", "one monospace face, reverse-video selection, brackets over glyphs", {
    x: 12, y: 360, width: 500, size: TYPE.micro, color: C.faint
  });

  // 11 Tray menu.
  shell = makeShell(root, "Screen / 11 Tray menu", positions[10][0], positions[10][1], {
    composer: false, members: false, guildTabs: false, daemonState: "daemon:online"
  });
  const tray = MASTERS.tray || null;
  if (tray) {
    const instance = tray.createInstance();
    instance.name = "Tray menu instance";
    shell.root.appendChild(instance);
    instance.x = 840; instance.y = 100;
  } else {
    addFrame(shell.root, "Tray menu placeholder", 840, 100, 280, 96, { fill: C.panel, stroke: C.border });
  }
  addText(shell.root, "Tray note",
    "StatusNotifierItem tray. GNOME's stock shell needs an AppIndicator extension; without it the tray is simply not displayed.",
    { x: 420, y: 240, width: 600, size: TYPE.status, color: C.muted });
  addText(shell.root, "Tray menu items", "Open ovvc GUI\n2 peers  |  ovvc-daemon " + VERSION + "\nQuit daemon", {
    x: 420, y: 300, size: TYPE.ui12, color: C.text
  });

  // 12 Empty state.
  shell = makeShell(root, "Screen / 12 Empty state", positions[11][0], positions[11][1], {
    composer: false, members: false, guildTabs: false, sidebar: false,
    reconnect: true, net: "net:offline", communeLabel: "commune:-", statusChannel: "channel:-", unread: false
  });
  const emptyTranscript = shell.central.findOne((node) => node.name === "Transcript");
  if (emptyTranscript) emptyTranscript.remove();
  shell.central.counterAxisAlignItems = "CENTER";
  addText(shell.central, "Empty brand", "ovvc", { size: 26, color: C.accent, weight: "bold" });
  addText(shell.central, "Empty tagline", "a terminal for peers", { size: TYPE.ui12, color: C.faint });
  addText(shell.central, "Empty waiting", "waiting for daemon...", { size: TYPE.ui14, color: C.bright });
  addText(shell.central, "Empty command", "$ ovvc-daemon", { size: TYPE.ui12, color: C.muted });
  addText(shell.central, "Empty retry", "[ retry ]", { size: TYPE.ui12, color: C.text });
  addText(shell.central, "Empty no communes", "no communes", { size: TYPE.ui14, color: C.bright });
  addText(shell.central, "Empty join", "create one, or join a peer with an invite code", {
    width: 700, size: TYPE.ui12, color: C.muted
  });
  addText(shell.central, "Empty actions", "[ create commune ]   [ join ]", { size: TYPE.ui12, color: C.text });
  addText(shell.central, "Empty no messages", "-- no messages --", { size: TYPE.body, color: C.muted });
  addText(shell.central, "Empty say", "say something to start the channel", { size: TYPE.small, color: C.faint });

  return root;
}

async function buildTopology(host) {
  const width = 1800;
  const root = addPageRoot(host, PAGE_NAMES[4], width, 1700, C.background);
  addPageHeader(root, PAGE_NAMES[4], "The two-plane model from MEDIA-TOPOLOGY.local.md and DEVROADMAP.local.md. The durable plane is a mesh with RAID shards and replicas; media uses a star with an elected hub, or direct peer-to-peer for a 1:1 call.", width);

  function node(parent, name, x, y, label, accent) {
    const box = addFrame(parent, "Node / " + name, x, y, 108, 54, {
      fill: C.panel, stroke: accent ? C.accent : C.border
    });
    addText(box, "Label", label, { x: 10, y: 18, size: TYPE.ui12, color: accent ? C.bright : C.text });
    return box;
  }
  function line(parent, x1, y1, x2, y2, color) {
    const minX = Math.min(x1, x2), minY = Math.min(y1, y2);
    const vector = figma.createVector();
    vector.name = "Link";
    vector.vectorPaths = [{
      windingRule: "NONE",
      data: "M " + (x1 - minX) + " " + (y1 - minY) + " L " + (x2 - minX) + " " + (y2 - minY)
    }];
    vector.fills = [];
    vector.strokes = [solid(color || C.border)];
    vector.strokeWeight = 1;
    parent.appendChild(vector);
    vector.x = minX; vector.y = minY;
    return vector;
  }

  // Durable mesh.
  const mesh = addFrame(root, "Diagram / durable mesh", 80, 220, 800, 520, { fill: C.panel, stroke: C.border });
  addText(mesh, "Diagram title", "Text and commune state: primary mesh", { x: 16, y: 14, size: 16, color: C.bright, weight: "bold" });
  addText(mesh, "Diagram subtitle", "signed event log · RAID shards · replicas · no media hub", {
    x: 16, y: 38, size: 10, color: C.muted
  });
  const meshNodes = [
    ["A", 330, 90], ["B", 540, 160], ["C", 470, 360], ["D", 250, 410], ["E", 150, 220]
  ];
  meshNodes.forEach((entry) => node(mesh, entry[0], entry[1], entry[2], "peer " + entry[0], false));
  line(mesh, 438, 117, 540, 187, C.border);
  line(mesh, 594, 214, 524, 360, C.border);
  line(mesh, 470, 414, 358, 437, C.border);
  line(mesh, 250, 437, 204, 274, C.border);
  line(mesh, 204, 247, 330, 117, C.border);
  line(mesh, 330, 117, 524, 360, C.accent_dim);
  addText(mesh, "Shard note", "shard manifest · replica 2/5 · Merkle proofs", {
    x: 16, y: 470, size: 10, color: C.cyan
  });

  // Star.
  const star = addFrame(root, "Diagram / commune star", 920, 220, 800, 520, { fill: C.panel, stroke: C.border });
  addText(star, "Diagram title", "Commune voice/video: star with elected hub", { x: 16, y: 14, size: 16, color: C.bright, weight: "bold" });
  addText(star, "Diagram subtitle", "every leaf opens one media connection to the hub", {
    x: 16, y: 38, size: 10, color: C.muted
  });
  node(star, "Hub", 350, 210, "hub / master", true);
  node(star, "L1", 120, 90, "leaf A", false);
  node(star, "L2", 580, 90, "leaf B", false);
  node(star, "L3", 120, 370, "leaf C", false);
  node(star, "L4", 580, 370, "leaf D", false);
  node(star, "Backup", 350, 400, "backup", false);
  line(star, 228, 117, 350, 237, C.border);
  line(star, 580, 117, 458, 237, C.border);
  line(star, 228, 424, 350, 264, C.border);
  line(star, 580, 424, 458, 264, C.border);
  line(star, 404, 426, 404, 264, C.yellow);
  addText(star, "Key note", "leaf → hub: pairwise key. hub decrypts, mixes audio per listener, re-encrypts to each recipient.", {
    x: 16, y: 470, width: 760, size: 10, color: C.text
  });

  // Direct 1:1.
  const direct = addFrame(root, "Diagram / direct call", 80, 800, 800, 360, { fill: C.panel, stroke: C.border });
  addText(direct, "Diagram title", "One-to-one call: direct peer to peer", { x: 16, y: 14, size: 16, color: C.bright, weight: "bold" });
  addText(direct, "Diagram subtitle", "no election, no hub, one pairwise key", {
    x: 16, y: 38, size: 10, color: C.muted
  });
  node(direct, "A", 180, 180, "peer A", false);
  node(direct, "B", 520, 180, "peer B", false);
  line(direct, 288, 207, 520, 207, C.accent);
  addText(direct, "Direct note", "one WebRTC connection · one pairwise E2EE key · no forwarding", {
    x: 16, y: 300, width: 760, size: 10, color: C.text
  });

  // Server-supported.
  const server = addFrame(root, "Diagram / server-supported", 920, 800, 800, 360, { fill: C.panel, stroke: C.border });
  addText(server, "Diagram title", "Server-supported commune: server as hub", { x: 16, y: 14, size: 16, color: C.bright, weight: "bold" });
  addText(server, "Diagram subtitle", "server preferred while alive, never required", {
    x: 16, y: 38, size: 10, color: C.muted
  });
  node(server, "Server", 340, 140, "server / hub", true);
  node(server, "A", 140, 90, "participant", false);
  node(server, "B", 540, 90, "participant", false);
  node(server, "C", 140, 240, "participant", false);
  node(server, "Backup", 540, 240, "participant / backup", false);
  line(server, 248, 117, 340, 167, C.border);
  line(server, 540, 117, 448, 167, C.border);
  line(server, 248, 267, 340, 194, C.border);
  line(server, 540, 267, 448, 194, C.yellow);
  addText(server, "Server note", "if the server dies, the backup re-keys each participant and continues; text and history stay on the durable mesh.", {
    x: 16, y: 300, width: 760, size: 10, color: C.text
  });

  // Notes.
  addSectionTitle(root, "Pairwise keys and trust", 80, 1210, "Editable notes from the design record.", 1640);
  addText(root, "Topology / security note",
    "A channel call uses leaf-to-hub pairwise keys. The hub decrypts, mixes or selects, and re-encrypts to each recipient. The hub sees the call in plaintext when it mixes, so the UI must show its identity, trust tier, key epoch and connection quality. A leaf cannot decrypt another leaf's media, and no outside peer can decrypt the call. A paranoid commune can force mesh, or a star with pairwise forwarding and no mixing. A 1:1 call uses one pairwise key and is true peer-to-peer E2EE. Key epochs rotate on every roster change and on hub failover.",
    { x: 80, y: 1280, width: 780, size: 12, color: C.text });
  addText(root, "Topology / election note",
    "Election inputs: trust tier, reachability, RTT, upload, battery and uptime, plus active calls already hosted, call frequency, a short cooldown after being a hub, upload/download headroom, CPU load and core count, hardware encode/decode, worst-case RTT to every member, reachability for every member, and thermal or battery state. Use eligibility floors first, then a deterministic score with a tie-break. The backup re-keys each leaf on takeover; the target is two to three seconds before audio resumes.",
    { x: 920, y: 1280, width: 780, size: 12, color: C.text });
  addText(root, "Topology / status note",
    "Implementation status: the two-person pipeline is direct WebRTC with one pairwise key and no forwarding. The star hub itself, CallScope, HubPolicy, leaf-to-hub key selection, mixing, server-hub mode and capacity-aware election are the next media phase. The durable RAID shard and replica work remains separate.",
    { x: 80, y: 1480, width: 1620, size: 12, color: C.muted });
  return root;
}

async function buildLoadingPage(host) {
  const width = 1700;
  const root = addPageRoot(host, PAGE_NAMES[5], width, 1100, C.background);
  addPageHeader(root, PAGE_NAMES[5], "The eight 3×3 masks from assets/loading.gif, held for 140 ms each. The GIF is 384 × 512, eight frames, 14 centiseconds per frame. The widget paints shapes, not the GIF, and reads the active palette on every frame.", width);

  addSectionTitle(root, "Eight masks", 80, 200, "Head cell = accent. Other active cells = trail. Resting cells = faint, or muted on Paper. Row-major cell 0 is top-left.", 1500);
  LOADING_STATES.forEach((state, index) => {
    const frame = addFrame(root, "Loading frame / " + (index + 1), 80 + index * 190, 280, 150, 150, {
      fill: C.panel, stroke: C.border
    });
    const cell = 28, gap = 7;
    for (let i = 0; i < 9; i++) {
      const rect = figma.createRectangle();
      rect.name = "Cell " + (i + 1) + (i === state.head ? " / head" : (state.active.includes(i) ? " / trail" : " / resting"));
      rect.resize(cell, cell);
      rect.x = 20 + (i % 3) * (cell + gap);
      rect.y = 20 + Math.floor(i / 3) * (cell + gap);
      rect.cornerRadius = 4;
      rect.fills = [solid(i === state.head ? LOADING.head : (state.active.includes(i) ? LOADING.trail : LOADING.resting))];
      frame.appendChild(rect);
    }
    addText(root, "Loading caption / " + (index + 1), "state " + (index + 1) + " · " + (index * 140) + " ms", {
      x: 80 + index * 190, y: 440, size: 10, color: C.muted
    });
    addText(root, "Loading mask / " + (index + 1), "active: " + state.active.join(", ") + " · head " + state.head, {
      x: 80 + index * 190, y: 456, width: 170, size: 9, color: C.faint
    });
  });

  addSectionTitle(root, "Actual size and presets", 80, 520, "The widget default is cell 4, gap 1, side 14. The large specimens above use cell 28 and gap 7.", 1500);
  let px = 80;
  ["phosphor", "amber", "ice", "paper"].forEach((key) => {
    const palette = PALETTES[key];
    addText(root, "Actual loader label / " + key, palette.label, { x: px, y: 600, size: 10, color: C.muted });
    const frame = addFrame(root, "Actual loader / " + key, px, 620, 14, 14, {});
    for (let i = 0; i < 9; i++) {
      const rect = figma.createRectangle();
      rect.name = "Cell " + (i + 1);
      rect.resize(4, 4);
      rect.x = (i % 3) * 5;
      rect.y = Math.floor(i / 3) * 5;
      rect.cornerRadius = 1;
      rect.fills = [solid(i === 4 ? palette.loading.head : palette.loading.resting)];
      frame.appendChild(rect);
    }
    addText(root, "Actual loader meta / " + key, palette.loading.head + " / " + palette.loading.trail + " / " + palette.loading.resting, {
      x: px, y: 642, size: 9, color: C.faint
    });
    px += 240;
  });

  addSectionTitle(root, "Cadence and placement", 80, 720, "", 1500);
  addText(root, "Loading cadence note",
    "140 ms per mask; the cycle repeats every 1.12 s. The widget asks for a repaint at the next mask boundary only while the square is visible. It reads the installed palette on every frame, so a live theme change restyles the loader without a restart.",
    { x: 80, y: 790, width: 760, size: 12, color: C.text });
  addText(root, "Loading placement note",
    "Places the loader appears today: daemon reconnect beside daemon:offline; guild connect pending in the status bar; loading older messages; pending attachment send; profile loading; and the tray icon uses a separate hardcoded 16 × 16 3×3 grid in #39ff14. The tray mark is not the accent colour.",
    { x: 900, y: 790, width: 720, size: 12, color: C.text });
  return root;
}

async function buildCopyPage(host) {
  const width = 1900;
  const height = 7000;
  const root = addPageRoot(host, PAGE_NAMES[6], width, height, C.background);
  addPageHeader(root, PAGE_NAMES[6], "A high-signal table of visible GUI strings, with screen, source file:line, current text and a blank user-change column. The exhaustive 341-row Markdown table is design/COPY-INVENTORY.md. Nothing here is reworded.", width);

  addText(root, "Copy table / source note", "Source abbreviations: ui.rs = crates/ovvc-gui/src/ui.rs, app.rs = crates/ovvc-gui/src/app.rs, state.rs = crates/ovvc-gui/src/state.rs, tray.rs = crates/ovvc-daemon/src/tray.rs. Line numbers can drift.", {
    x: 80, y: 172, width: 1740, size: 10, color: C.muted
  });

  const columns = [
    { key: "id", label: "ID", width: 60 },
    { key: "screen", label: "Screen / component", width: 170 },
    { key: "source", label: "Source", width: 210 },
    { key: "text", label: "Current text", width: 780 },
    { key: "change", label: "User change (blank)", width: 360 }
  ];
  const tableX = 80, tableY = 200, tableW = 1740;
  const header = addAuto(root, "Copy table / header", "HORIZONTAL", {
    w: tableW, gap: 0, pad: 0, align: "CENTER", primary: "FIXED", counter: "FIXED",
    fill: C.panel, stroke: C.border
  });
  header.x = tableX; header.y = tableY;
  for (const column of columns) {
    const cell = addFrame(header, "Header cell / " + column.key, 0, 0, column.width, 30, {
      fill: C.panel, stroke: C.border
    });
    addText(cell, "Header text", column.label, { x: 6, y: 8, size: 10, color: C.bright, weight: "bold" });
  }

  let y = tableY + 30;
  for (const row of COPY_ROWS) {
    const rowFrame = addAuto(root, "Copy row / " + row[0], "HORIZONTAL", {
      w: tableW, gap: 0, pad: 0, align: "MIN", primary: "FIXED", counter: "AUTO",
      fill: C.background, stroke: C.border
    });
    rowFrame.x = tableX; rowFrame.y = y;
    const values = [row[0], row[1], row[2], row[3], " "];
    for (let i = 0; i < columns.length; i++) {
      const cell = addAuto(rowFrame, "Cell / " + row[0] + " / " + columns[i].key, "VERTICAL", {
        w: columns[i].width, gap: 0, padX: 6, padY: 4, align: "MIN",
        primary: "FIXED", counter: "AUTO",
        fill: C.background, stroke: C.border
      });
      addText(cell, "Value", values[i], {
        width: columns[i].width - 12,
        size: columns[i].key === "text" ? 10 : 9,
        color: columns[i].key === "text" ? C.text : (columns[i].key === "change" ? C.faint : C.muted)
      });
    }
    y += Math.max(24, rowFrame.height);
  }

  const handoffY = y + 80;
  addSectionTitle(root, "Handoff", 80, handoffY, "Rules for the later copy and layout update. The user supplies the change list; this file does not rewrite copy in advance.", 1740);
  addText(root, "Handoff / keyboard",
    "Keyboard and focus: Enter sends from the composer; Shift+Enter adds a newline; Escape closes the active dialog; F8 is push-to-talk while PTT is on. The theme does not define a separate focus ring: focus is the input background plus a 1 px border (the active widget stroke is accent). Keep the focus order and keyboard path intact when a string or control moves.",
    { x: 80, y: handoffY + 80, width: 820, size: 12, color: C.text });
  addText(root, "Handoff / contrast",
    "Contrast: text on background is the primary readable pair; muted and faint are metadata. Paper falls back from faint to muted for the loading resting cell because faint is below 4.5:1. Do not introduce a low-contrast label for information a user needs to act on. All borders are 1 px; hierarchy comes from brightness, not weight or shadow.",
    { x: 940, y: handoffY + 80, width: 820, size: 12, color: C.text });
  addText(root, "Handoff / wiring",
    "Wiring rule: no control may be shown if it is not wired. The current UI already marks placeholders honestly: forum threads, relay-only mode, IP hiding, telemetry, block list, media playback, moderation, channel deletion and policy enforcement. If a control is deleted, remove its handler, shortcut, tooltip and focus stop. If a string moves, keep the focus order.",
    { x: 80, y: handoffY + 210, width: 820, size: 12, color: C.text });
  addText(root, "Handoff / editing",
    "Editing: every label is a live text layer. Component masters live on ovvc / 02 Components; screen instances can be detached if a one-off layout change is needed. Paint styles are named ovvc/<theme>/colors.<field>; text styles are ovvc/type/<name>. Re-running the plugin in a file that already has an ovvc / page is refused, so duplicate the file or use a fresh one.",
    { x: 940, y: handoffY + 210, width: 820, size: 12, color: C.text });
  addText(root, "Handoff / source",
    "Source snapshot: main at b4cd41d, 2026-11-16. crates/ovvc-gui/src/ui.rs was being edited by another agent while this inventory was captured; line numbers can drift, function names and field names are stable. The plugin was syntax-checked, not run in Figma in this session.",
    { x: 80, y: handoffY + 340, width: 1680, size: 11, color: C.muted });
  return root;
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

async function main() {
  const pageSpecs = [
    { name: COVER_PAGE, w: 1440, h: 1000, build: buildCover },
    { name: PAGE_NAMES[1], w: 1800, h: 1700, build: buildTokens },
    { name: PAGE_NAMES[2], w: 1800, h: 3800, build: buildComponents },
    { name: PAGE_NAMES[3], w: 3900, h: 3600, build: buildScreens },
    { name: PAGE_NAMES[4], w: 1800, h: 1700, build: buildTopology },
    { name: PAGE_NAMES[5], w: 1700, h: 1100, build: buildLoadingPage },
    { name: PAGE_NAMES[6], w: 1900, h: 7000, build: buildCopyPage }
  ];

  await figma.loadAllPagesAsync();
  const initialPages = figma.root.children;
  const existing = initialPages.find((page) => page.name.indexOf("ovvc / ") === 0);
  if (existing) {
    figma.notify("ovvc design source: page \"" + existing.name + "\" already exists. Use a fresh blank file or duplicate this file; nothing was changed.", { error: true, timeout: 15000 });
    figma.closePlugin();
    return;
  }

  FONTS = await chooseFont();
  buildStyles();

  let coverPage = null;
  if (initialPages.length === 1 && initialPages[0].children.length === 0) {
    coverPage = initialPages[0];
    coverPage.name = COVER_PAGE;
  } else {
    try {
      coverPage = figma.createPage();
      coverPage.name = COVER_PAGE;
    } catch (error) {
      figma.notify("ovvc design source needs a fresh blank file: the current file has no blank page and a new page could not be created. Nothing was changed.", { error: true, timeout: 15000 });
      figma.closePlugin();
      return;
    }
  }
  await figma.setCurrentPageAsync(coverPage);
  coverPage.backgrounds = [solid(C.background)];
  const coverRoot = await pageSpecs[0].build(coverPage);

  let lastPage = coverPage;
  let lastPageHeight = pageSpecs[0].h;
  let fallbackCursor = 0;
  let fallbackCount = 0;

  for (let index = 1; index < pageSpecs.length; index++) {
    const spec = pageSpecs[index];
    let host = null;
    let fallback = false;
    try {
      const page = figma.createPage();
      page.name = spec.name;
      await figma.setCurrentPageAsync(page);
      page.backgrounds = [solid(C.background)];
      host = page;
      lastPage = page;
      lastPageHeight = spec.h;
    } catch (error) {
      fallback = true;
      if (fallbackCursor === 0) fallbackCursor = lastPageHeight + 80;
      const section = addFrame(lastPage, spec.name + " — section (Starter 3-page fallback)", 0, fallbackCursor, spec.w, spec.h, {
        fill: C.background, stroke: C.border
      });
      section.clipsContent = false;
      host = section;
      fallbackCursor += spec.h + 80;
      fallbackCount += 1;
    }
    const root = await spec.build(host);
    if (!fallback) {
      figma.viewport.scrollAndZoomIntoView([root]);
    }
  }

  await figma.setCurrentPageAsync(coverPage);
  figma.viewport.scrollAndZoomIntoView([coverRoot]);

  const pageSummary = fallbackCount === 0
    ? "Built 7 editable pages."
    : "Built 7 sections, but this file is on the Starter 3-page limit: " + fallbackCount + " sections are stacked as frames on the last page.";
  const warningSummary = BUILD_WARNINGS.length
    ? " " + BUILD_WARNINGS.length + " non-fatal warnings were recorded; see the plugin console and design/FIGMA.local.md."
    : "";
  figma.notify(pageSummary + warningSummary + " Copy is editable; Copy TBD tags are placeholders.", { timeout: 15000 });
  figma.closePlugin(pageSummary + warningSummary);
}

main().catch((error) => {
  const message = "ovvc design source failed: " + String(error && error.stack ? error.stack : error);
  console.error(message);
  figma.notify(message, { error: true, timeout: 20000 });
  figma.closePlugin("ovvc design source failed. See the plugin console.");
});
