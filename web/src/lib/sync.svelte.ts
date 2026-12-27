// The viewer's side of sync: the socket, and the wasm (crates/carnet-web)
// that does everything else. Frames from the socket go into the wasm;
// frames it has to send go out; what it keeps is kept, sealed.

import init, {
  Join,
  Vault,
  app_version,
  code_from_link,
  import_most,
  import_names,
  invite_from,
  is_picture_name,
  max_sealed,
  protocol,
  state_refusal,
} from '../wasm/carnet_web.js';
import { tick } from 'svelte';
import * as sealed from './sealed';
import * as db from './db';
import * as passkey from './passkey';
import { AfterQuiet, Coalesced, withCard } from './coalesce';
import { Shown } from './shown';
import { type Entry, putFile, Uploads } from './uploads';
import { Pending, recover } from './pending';
import { Tabs } from './tabs';
import { linkAction, numbered, offlineStatus } from './words';
import { pastedStem } from './stem';
import { importedWords, isMarkdownName, notImportedWords, refusedWords, type Attached } from './files';

export type Note = {
  key: string;
  title: string;
  folder: string;
  pinned: boolean;
  trashed: boolean;
  snippet: string;
  done: number;
  todos: number;
  modified: number;
};

/// A folder made, renamed or moved: its path; or why it wasn't, in words.
export type FolderDone = { to: string } | { why: string };

/// A folder deleted: the folders that went, and the notes put in Deleted.
export type FolderGone = { folders: string[]; notes: string[] };

export type Device = { id: string; name: string | null; seen: number; you: boolean; online: boolean };

/// A passkey of the account: `id` names its slot, `credential` is its id
/// in the passkey manager (hex), `made` when it was added.
export type Passkey = { id: string; name: string | null; credential: string; made: number };

/// An invite waiting, and its code as the vault keeps it (null for one made
/// before Carnet kept codes there); an account on the server. The owner's
/// devices see these (docs/SYNC.md §6).
export type Invite = { hash: string; until: number; code: string | null };
export type Account = { id: string; owner: boolean; made: number; seen: number; devices: number; you: boolean };
export type Invites = { owner: boolean; waiting: Invite[]; accounts: Account[] };

/// What the account keeps on the server (sealed bytes), and may: `limit`
/// null on a server of one's own; `until` null for no end.
export type Usage = { notes: number; files: number; limit: number | null; writable: boolean; plan: string; until: number | null };

/// `by`: "here", a device's id, or null for a version that didn't say.
export type Past = { version: string; time: number; what: string; by: string | null; added: number; removed: number };

/// A file to put or fetch, by its link: `body` a put's sealed bytes.
type Transfer = { id: string; url: string; put: boolean; body?: Uint8Array<ArrayBuffer> };

type Said =
  | { devices: Device[] }
  | { code: string }
  | { paired: string }
  | { pairFailed: string }
  | { recoverySet: true }
  | { rekeyed: true }
  | { moreToCome: true }
  | { removed: true; account: boolean }
  | { outdated: string; syncing: boolean }
  | { invites: Invites }
  | { uploaded: string }
  | { usage: Usage }
  | { password: { allowed: boolean; id: string | null; only: string | null } }
  | { passwordSet: true }
  | { passkeys: Passkey[] }
  | { passkeySet: true }
  | { writable: true }
  | { readOnly: true };

const IDENTITY = 'identity';
const STATE = 'state';
/// Words typed and not yet in what's kept (`STATE`), a record a note,
/// sealed: this, the page id, then the note key (pending.ts).
const PENDING = 'pending:';
/// How soon what's kept is kept again after an edit: the edit goes to the
/// server then (`Sync.flush`).
const KEEP_EDITS = 250;
const SAVE_FAILED = 'This browser couldn’t save your latest changes. Keep Carnet open and check the available storage.';
const EXPORT_FAILED = 'Some attachments couldn’t be read for download. Keep this browser’s copy and check the original files before forgetting it.';
const CHECK_INCOMPLETE = 'Carnet couldn’t check all unsent changes. Keep this browser’s copy and reload to try again.';
/// How long typing pauses before the notes are listed again.
const TYPING_PAUSE = 1000;
/// A file's sealed bytes, kept here: this, then its id (`picture:`, as
/// kept since only pictures synced).
const FILE = 'picture:';
/// Said on `window` when the notes change: pictures.ts asks again for
/// those not found.
export const NOTES_CHANGED = 'carnet-notes-changed';
/// Why `picture` fails for a picture the vault names and the server
/// hasn't got; any other failure is one the vault doesn't name
/// (pictures.ts says which).
export const NOT_ON_SERVER = 'not on the server';
/// What the server says of files offered while the account is full
/// (`carnet_sync::session::FULL`): taken back once there's room.
const FULL = 'This account is full, so new files stay on this device for now. Delete some, or move to a bigger plan.';
/// A pairing or invite link opened in a browser that's in an account.
const ALREADY_IN = 'This browser is already in an account, so the link wasn’t used.';
/// Whether the server takes a new file now (`Usage::has_room`).
const hasRoom = (u: Usage) => u.writable && (u.limit === null || u.notes + u.files < u.limit);
/// Files put in here and not yet on the server: `[path, id]`s, sealed
/// like the rest (`Uploads`).
const UPLOADS = 'uploads';
/// How long a file that didn't go waits before it's tried again, at
/// first; then twice as long each time, up to `FILE_RETRY_MOST`.
const FILE_RETRY = 15_000;
const FILE_RETRY_MOST = 300_000;
/// The notes the server may not have as they are here (`Vault::unsent`),
/// sealed: kept so a reload still knows, before the server says.
const UNSENT = 'unsent';
/// How many notes are made ready to keep at a time, the page drawn
/// between (`keepSoon`): a few hundred small notes are some 20 ms.
const KEEP_AT_ONCE = 300;
/// The name this browser was given, if one was (sealed like the rest):
/// the browser's own if not.
const NAME = 'name';

/// Without an identity, existing notes and drafts cannot be associated
/// with a new pairing. Leave them untouched, even on an older setup tab.
async function setupRefusal(): Promise<string | null> {
  const keys = await db.keys();
  if (keys.includes(IDENTITY)) return 'Carnet is already connected in another tab. Reload this page.';
  if (keys.some((k) => k === STATE || k === 'revision' || k === UPLOADS || k === UNSENT || k.startsWith(PENDING) || k.startsWith(FILE))) {
    return 'This browser has saved notes or files but no identity. The saved copy has been left untouched.';
  }
  return null;
}

/// What this browser is called in the other devices' lists: the browser
/// and the system, "Safari on iPhone", "Chrome on Mac".
function deviceName(): string {
  const ua = navigator.userAgent;
  const on = /iPhone/.test(ua) ? 'iPhone' : /iPad/.test(ua) ? 'iPad' : /Android/.test(ua) ? 'Android' : /Mac/.test(ua) ? 'Mac' : /Windows/.test(ua) ? 'Windows' : /Linux/.test(ua) ? 'Linux' : '';
  const browser = /Edg\//.test(ua) ? 'Edge' : /Firefox|FxiOS/.test(ua) ? 'Firefox' : /Chrome|CriOS/.test(ua) ? 'Chrome' : /Safari/.test(ua) ? 'Safari' : 'A browser';
  return on ? `${browser} on ${on}` : browser;
}

/// A message as a sentence: capital first, a full stop last.
function sentence(s: string): string {
  const t = s.trim();
  if (!t) return t;
  const c = t.charAt(0).toUpperCase() + t.slice(1);
  return /[.!?]$/.test(c) ? c : `${c}.`;
}

/// The socket, with the protocol this build speaks (a server that no
/// longer takes it says so, `compat`), and which app this is, for the
/// server's counts: the web app, installed or in a tab.
function socketUrl(): string {
  const installed = matchMedia('(display-mode: standalone)').matches;
  const app = installed ? 'web-installed' : 'web';
  return `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/v1/sync?protocol=${protocol()}&app=${app}&version=${encodeURIComponent(app_version())}`;
}

class Sync {
  phase = $state<'loading' | 'setup' | 'ready'>('loading');
  /// In plain words, for the page to say.
  status = $state('');
  /// Changes (a note's, or the library's) the server isn't known to keep
  /// yet: offline, read only, or on their way.
  waiting = $state(0);
  /// Files put in here the server hasn't got yet: on their way, or
  /// held back (the account full, or read only).
  filesWaiting = $state(0);
  /// Why they wait, when it's something that won't mend by itself (the
  /// server's file storage out of reach from here), in words; they're
  /// tried again all the same.
  filesHeld = $state<string | null>(null);
  private errorMessage = $state<string | null>(null);
  private storageFailed = $state(false);
  private retrySave?: ReturnType<typeof setTimeout>;
  private retryDelay = 2000;

  get error(): string | null {
    return this.storageFailed ? SAVE_FAILED : this.errorMessage;
  }

  set error(value: string | null) {
    this.errorMessage = value;
  }

  private storageFailure() {
    this.storageFailed = true;
    if (!this.vault || this.retrySave !== undefined) return;
    this.retrySave = setTimeout(() => {
      this.retrySave = undefined;
      void this.keepNow();
    }, this.retryDelay);
    this.retryDelay = Math.min(60_000, this.retryDelay * 2);
  }

  private storageRecovered() {
    clearTimeout(this.retrySave);
    this.retrySave = undefined;
    this.retryDelay = 2000;
    this.storageFailed = false;
  }
  joining = $state(false);
  // Replaced whole, never changed in place: raw, so ten thousand notes
  // aren't each wrapped to watch for changes.
  notes = $state.raw<Note[]>([]);
  /// Keys before and after recovering drafts on opening (pending.ts).
  recovered = $state.raw(new Map<string, string>());
  folders = $state.raw<string[]>([]);
  account = $state('');
  /// Bumped when notes change, so an open note draws itself again.
  version = $state(0);
  /// The account's devices, once asked for; `null` until they come.
  devices = $state<Device[] | null>(null);
  /// What the account keeps on the server, asked with the devices.
  usage = $state<Usage | null>(null);
  /// The account can't write for now (a plan lapsed, a suspension), as
  /// the server said: the status line and Settings say so, once.
  readOnly = $state(false);
  /// The server will stop taking this app soon: why, for Settings.
  updateSoon = $state<string | null>(null);
  /// What the server said it can do (`compat::feature`), as it greeted
  /// this browser last: what Settings offers.
  features = $state<string[]>([]);
  /// With the devices: whether the server takes passwords, the email the
  /// account's password signs in as, and the only one it may here (a
  /// hosted service: the email signed up with), if the server says one.
  password = $state<{ allowed: boolean; id: string | null; only: string | null } | null>(null);
  /// Counts each password set (or taken away), for a screen to follow.
  passwordSets = $state(0);
  /// With the devices: the account's passkeys, the oldest first.
  passkeys = $state<Passkey[] | null>(null);
  /// Whether this browser can make and use passkeys Carnet can: known
  /// once started.
  passkeySupport = $state<passkey.Support>('no');
  /// A passkey being made here, until the server keeps it.
  addingPasskey = $state(false);
  /// A pairing open here: the code for the new device to type.
  code = $state<string | null>(null);
  /// The device that came in by the last code, by id.
  paired = $state<string | null>(null);
  /// Recovery words just made: shown once, kept nowhere, when the server
  /// has said it keeps the code.
  words = $state<string | null>(null);
  /// Recovery words made, the server not yet saying it keeps them: never
  /// shown before, so words it didn't take aren't written down.
  wordsWaiting = $state<string | null>(null);
  /// Whether the account has a recovery code, by the last list of
  /// devices; `null` until one has come.
  recovery = $state<boolean | null>(null);
  /// Whether this account is the server's owner's, and its invites and
  /// accounts, once asked for; `null` until they come.
  invites = $state<Invites | null>(null);
  /// The invite just made: its code, shown until put away.
  invite = $state<string | null>(null);
  /// A line said for a moment at the foot of the page, and what its
  /// button undoes, if it has one.
  notice = $state<string | null>(null);
  noticeUndo = $state<(() => void) | null>(null);
  private noticeTimer: ReturnType<typeof setTimeout> | undefined;
  /// A pairing code from the link this page was opened by (a QR code),
  /// for the pair screen to use.
  linked = $state<string | null>(null);
  /// Removed from the account, as the server says, with notes or files
  /// here it may not have: why, for the page to say, until this browser
  /// is forgotten. Nothing is wiped on the server's word alone.
  removed = $state<string | null>(null);
  checkingUnsent = $state(false);
  /// Then: how many notes, and files, weren't sent.
  unsentCounts = $state<{ notes: number; files: number }>({ notes: 0, files: 0 });

  private vault: Vault | null = null;
  private join: Join | null = null;
  private ws: WebSocket | null = null;
  private wait = 1000;
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private saveTimer: ReturnType<typeof setTimeout> | undefined;
  /// Edits made, counted; and the last not yet in what's kept here, held
  /// back from the server till it is (0: none).
  private edits = 0;
  private held = 0;
  /// The notes listed again, and kept, after frames that changed some:
  /// soon, but no more often than listing them allows. Ten thousand notes
  /// coming one by one are listed a few times a second, each time from
  /// one reading of the vault, not once a frame.
  private lists = new Coalesced(() => {
    this.refresh();
    this.save();
  });
  /// After typing, the note's own card at once, and the notes listed
  /// again once it pauses (`edit`).
  private afterTyping = new AfterQuiet(() => this.lists.ask(), TYPING_PAUSE);
  private pictures = new Shown();
  private wanted = new Map<string, { done: (blob: Blob) => void; fail: (e: Error) => void }[]>();
  private pruneTimer: ReturnType<typeof setTimeout> | undefined;
  private wantDevices = false;
  /// The passkey a sign-in is using, by its credential id: forgotten in
  /// the passkey manager if the server has no slot for it.
  private signingInWith: Uint8Array<ArrayBuffer> | null = null;
  /// The notes the server may not have, as last kept (`UNSENT`).
  private unsent: string[] = [];
  /// The files on their way, as kept across a reload.
  private uploads = new Uploads({ read: () => readUploads(), write: (list) => setUploads(list) });
  private tabs = new Tabs();
  private revision?: string;
  private consumed: string[] = [];
  private draftPrefix = PENDING + this.tabs.id + ':';

  /// Words typed and not yet kept with the rest: kept apart at once, so a
  /// reload loses none (pending.ts). The editor says what it types.
  readonly pending = new Pending({
    put: (key, e) => sealed.put(this.draftPrefix + key, new TextEncoder().encode(JSON.stringify(e))),
    del: (key) => db.delMany([this.draftPrefix + key]),
  }, () => { this.storageFailure(); });
  /// Files that didn't go, tried again: when, and the wait.
  private fileTimer: ReturnType<typeof setTimeout> | undefined;
  private fileWait = FILE_RETRY;

  async start() {
    try {
      await init();
    } catch {
      this.error = "Carnet couldn't load. Check the connection and reload the page.";
      return;
    }
    void passkey.support().then((s) => (this.passkeySupport = s));
    // Opened by a pairing or invite link; or one opened in this tab later.
    const linked = this.takeLink();
    addEventListener('hashchange', () => this.takeLink());
    // Back online: connected again at once, not when the wait is up.
    addEventListener('online', () => this.reconnect());
    // Gone offline: said at once, whether or not anything waits to be
    // sent; the network gone closes no socket, so it's dropped here, and
    // connected again when the browser is back online.
    addEventListener('offline', () => this.wentOffline());
    try {
      await this.tabs.start(() => { void this.readOtherTab(); });
      addEventListener('beforeunload', (event) => {
        if (this.error !== SAVE_FAILED) return;
        event.preventDefault();
        event.returnValue = true;
      });
      await this.tabs.exclusive(() => this.open());
      if (this.vault) {
        this.refresh();
        this.phase = 'ready';
        await this.resumeUploads();
        if (!this.vault) return;
        this.flush();
        this.connect();
      }
    } catch (e) {
      if (e instanceof db.Newer) this.halt(e.message);
      else this.error = "Carnet couldn't open the notes kept in this browser. Reload the page to try again.";
    }
    if (linked && this.phase === 'ready') this.say(ALREADY_IN);
  }

  /// A pairing link (a QR code from another device), or a new account's
  /// (from a signup's email): its code taken off the address, so it isn't
  /// kept in the history, and filled in to connect with a click; never
  /// connected unasked. In an account already, said so. Whether it was one.
  private takeLink(): boolean {
    const act = linkAction(location.hash, this.phase);
    if (!act) return false;
    const href = location.href;
    const pairing = location.hash.startsWith('#pair=');
    history.replaceState(null, '', location.pathname + location.search);
    if (act === 'already') this.say(ALREADY_IN);
    else this.linked = (pairing ? code_from_link(href) : invite_from(href)) ?? null;
    return true;
  }

  /// Connected again now, the wait between tries begun afresh: the
  /// network is back.
  private wentOffline() {
    if (!this.vault || this.join) return;
    clearTimeout(this.retryTimer);
    this.status = offlineStatus(false);
    const ws = this.ws;
    if (!ws) return;
    this.ws = null;
    ws.close();
    this.vault.disconnected();
  }

  private reconnect() {
    this.wait = 1000;
    if (!this.vault || this.join || this.removed || this.phase !== 'ready') return;
    if (this.ws?.readyState === WebSocket.OPEN) return;
    clearTimeout(this.retryTimer);
    this.connect(true);
  }

  private resumeSharedUploads() {
    // Another tab may have attached a file while offline and closed.
    // Its note merges through the vault, but the upload queue is separate.
    const v = this.vault;
    void this.resumeUploads('reconnect').then(() => {
      if (this.vault === v && !this.removed) this.flush();
    }).catch((e) => {
      if (this.vault === v && e instanceof db.Newer) this.halt(e.message);
    });
  }

  /// What this browser keeps, opened, and the socket.
  private async open() {
    const me = await sealed.get(IDENTITY, true);
    if (!me) {
      this.error = await setupRefusal();
      if (!this.error) this.phase = 'setup';
      return;
    }
    this.linked = null;
    this.revision = await db.get<string>('revision');
    const state = (await sealed.get(STATE, true)) ?? new Uint8Array();
    if (!state.length && (this.revision || await db.get(STATE) !== undefined)) throw new Error('Missing snapshot');
    // Kept by a newer Carnet: left as it is, not started again over.
    const refused = state_refusal(state);
    if (refused) {
      this.halt(refused);
      return;
    }
    this.vault = Vault.open(location.origin, me, await myName(), state);
    this.account = this.vault.account();
    this.unsent = readList(await sealed.get(UNSENT));
    await this.recoverTyped('open');
  }

  /// A tab id separates live editors. Older Carnet drafts have no id.
  /// Replay and removal share the snapshot transaction, so another
  /// crash cannot replay a recovered note under a second new key.
  private async recoverTyped(when: 'open' | 'removal') {
    const v = this.vault;
    if (!v) return;
    const groups = new Map<string, string[]>();
    const staged = new Set(this.consumed);
    for (const name of await db.keys()) {
      if (!name.startsWith(PENDING) || name.startsWith(this.draftPrefix) || staged.has(name)) continue;
      const prefix = name.slice(0, name.lastIndexOf(':') + 1);
      const keys = groups.get(prefix) ?? [];
      keys.push(name.slice(prefix.length));
      groups.set(prefix, keys);
    }
    const recovered = new Map<string, string>();
    for (const [prefix, keys] of groups) {
      if (!await this.tabs.abandoned(prefix.slice(PENDING.length, -1))) continue;
      const placed = await recover(keys, v, {
        read: async (key) => {
          const bytes = await sealed.get(prefix + key);
          if (this.vault !== v) throw new Error('not open');
          return bytes;
        },
        save: (done) => {
          this.consumed.push(...done.map((k) => prefix + k));
          // On removal the caller is already saving under the vault lock.
          return when === 'removal' ? Promise.resolve(true) : this.keepVault(v);
        },
      });
      if (this.vault !== v) return;
      for (const [key, made] of placed) recovered.set(key, made);
    }
    if (when === 'open') this.recovered = recovered;
  }

  /// Check the marker under the writer lock even if a notification
  /// never came (a suspended tab, a crash just after the commit).
  private async mergeDisk(v: Vault) {
    const revision = await db.get<string>('revision');
    if (this.vault !== v || revision === this.revision) return;
    const me = await sealed.get(IDENTITY, true);
    const state = await sealed.get(STATE, true);
    if (this.vault !== v) return;
    if (!revision || !me || !state || !v.merge_saved(me, state)) throw new Error('Unable to merge browser notes');
    this.revision = revision;
    if (v.has_changed()) {
      this.refresh();
      this.flush();
    }
  }

  private async readOtherTab() {
    const v = this.vault;
    if (!v || this.phase !== 'ready') return;
    try {
      await this.tabs.exclusive(() => this.mergeDisk(v));
    } catch (e) {
      if (this.vault !== v) return;
      if (e instanceof db.Newer) this.halt(e.message);
      else this.storageFailure();
    }
  }

  /// Files put in here before a reload and not yet sent: sent again.
  /// Those not on their way after all (sent before the reload, its word
  /// lost) are forgotten from the list.
  private async resumeUploads(when: 'open' | 'reconnect' = 'open') {
    const v = this.vault;
    if (!v) return;
    try {
      await this.uploads.resume(
        async (id, path) => {
          if (!id) return null;
          try {
            const bytes = await sealed.get(FILE + id, true);
            if (this.vault !== v) return undefined;
            if (bytes && v.upload_id(bytes) === id) return bytes;
            // An acknowledged file can be fetched again. Otherwise the
            // only record of a missing pending file is this queue entry.
            if (v.file_id(path) === id) return null;
            this.error = 'A saved attachment is missing or damaged. Check browser storage and keep the original file.';
            return undefined;
          } catch (e) {
            if (e instanceof db.Newer) throw e;
            if (this.vault === v) this.error = 'A saved attachment couldn’t be read. Reload Carnet to try again.';
            return undefined;
          }
        },
        (path, bytes) => {
          if (this.vault !== v || this.removed) throw new Error('not open');
          return v.upload(path, bytes);
        },
        when === 'reconnect' ? undefined : () => {
          if (this.vault !== v) throw new Error('not open');
          return v.uploading();
        },
      );
    } catch (e) {
      if (this.vault !== v || this.removed) return;
      if (e instanceof db.Newer) throw e;
      // A refused cleanup write leaves the old list intact. Keep the
      // notes usable and reconnect so any readable files can still go.
      this.error = 'Couldn’t update saved attachments. Check browser storage and reload Carnet.';
    }
  }

  /// A picture from this device put in for a note in `folder`: kept here
  /// (sealed, as fetched ones are), shown at once, sent to the server and
  /// then the vault. Its `src`, as the note links it.
  /// Named by `stem` (a file's own name, made plain), or else by when it
  /// was put in, as a pasted one is.
  async addPicture(folder: string, file: File, stem?: string): Promise<string> {
    const v = this.vault;
    if (!v) throw new Error('not open');
    const { bytes, ext, type } = await pictureFile(file);
    const path = await this.putIn(v, () => stem ? v.file_free(`${stem}.${ext}`) : v.picture_free(pastedStem(new Date()), ext),
      bytes, 'That picture is over 32 MB, too big to sync.');
    this.pictures.add(path, new Blob([bytes], { type }));
    return fromFolder(folder, path);
  }

  /// A file of any other kind put in for a note in `folder`, as it is,
  /// under its own name in the attachments folder (the desktop's
  /// `import_attachment`): kept here, sent, then in the vault's files. Its
  /// `src`, as the note links it.
  async addFile(folder: string, file: File): Promise<string> {
    const v = this.vault;
    if (!v) throw new Error('not open');
    const bytes = new Uint8Array(await file.arrayBuffer());
    const path = await this.putIn(v, () => v.file_free(file.name), bytes, `“${file.name}” is over 32 MB, too big to sync.`);
    return fromFolder(folder, path);
  }

  /// Choose the name under the same lock that protects the upload list.
  /// Commit both records together before touching the live transfer queue.
  private async putIn(v: Vault, free: () => string, bytes: Uint8Array<ArrayBuffer>, tooBig: string) {
    if (this.vault !== v || this.removed) throw new Error('not open');
    const id = v.upload_id(bytes);
    if (!id) throw new Error(tooBig);
    return this.uploads.withList(async (list) => {
      await this.tabs.exclusive(() => this.mergeDisk(v));
      if (this.vault !== v || this.removed) throw new Error('not open');
      // Another tab's pending names may not be in our vault yet.
      const names = new Set(list.map(([path]) => path.toLowerCase()));
      let path = free();
      const name = path.split('/').at(-1)!;
      const dot = name.lastIndexOf('.');
      const stem = dot > 0 ? name.slice(0, dot) : name;
      const ext = dot > 0 ? name.slice(dot + 1) : '';
      for (let n = 2; names.has(path.toLowerCase()); n++) {
        path = v.picture_free(`${stem}-${n}`, ext);
      }
      await sealed.putMany([[FILE + id, bytes], [UPLOADS, uploadBytes([...list, [path, id]])]]);
      if (this.vault !== v || this.removed) throw new Error('not open');
      v.upload(path, bytes);
      this.flush();
      return path;
    });
  }

  /// Files put in a note in `folder`, as the desktop's paperclip, `/file`,
  /// a drop or a paste put them: a picture (by its name, or its kind) as a
  /// picture, any other file as it is, to link on a line of its own, each
  /// under its own name. What went in, in order; what couldn't (too big to
  /// sync, unreadable: a folder, say) is said, the first by name, and the
  /// rest still go. What the editor's `/file` and paperclip call.
  async attach(folder: string, files: Iterable<File>): Promise<Attached[]> {
    const v = this.vault;
    const out: Attached[] = [];
    let full = false;
    const refused: [string, string][] = [];
    for (const file of files) {
      if (this.vault !== v || this.removed) return [];
      const stem = file.name.replace(/\.[^.]*$/, '') || file.name;
      try {
        if (is_picture_name(file.name) || (file.type.startsWith('image/') && !file.name.includes('.'))) {
          out.push({ picture: true, name: file.name, src: await this.addPicture(folder, file, stem) });
        } else {
          out.push({ picture: false, name: file.name, src: await this.addFile(folder, file) });
        }
      } catch (e) {
        if (e instanceof Error && e.name === 'QuotaExceededError') full = true;
        refused.push([file.name, e instanceof Error ? e.message : String(e)]);
      }
    }
    if (this.vault !== v || this.removed) return [];
    const said = full ? 'Couldn’t save all attachments. Free up browser storage and try again.' : refusedWords(refused);
    if (said) this.say(said);
    return out;
  }

  /// The file a link in a note in `folder` leads to (`href` as the page
  /// shows it), as a path from the notes folder: one the vault names, or
  /// one on its way there from here. None for any other link.
  linkedFile(folder: string, href: string): string | undefined {
    return this.vault?.linked_file(folder, href);
  }

  linkedNote(folder: string, href: string): string | undefined {
    return this.vault?.linked_note(folder, href);
  }

  linkNotes(query: string): { id: string; title: string; path: string }[] {
    return JSON.parse(this.vault?.link_notes(query) ?? '[]');
  }

  linkSections(key: string): { name: string; fragment: string }[] {
    return JSON.parse(this.vault?.link_sections(key) ?? '[]');
  }

  /// The file at `path` (from the notes folder), whole: kept here for
  /// offline, or fetched, as a picture is.
  async file(path: string): Promise<Blob> {
    // Return decrypted bytes directly. The page's content policy
    // disallows fetching a blob: URL, even one we just made ourselves.
    const v = this.vault;
    if (!v) throw new Error('not open');
    const id = v.file_id(path) ?? await this.uploads.going(path);
    const kept = id ? await sealed.get(FILE + id) : null;
    if (this.vault !== v) throw new Error('not open');
    if (kept && v.upload_id(kept) === id) return new Blob([kept]);
    const requested = v.get_picture(path);
    if (!requested) throw new Error('not in the vault');
    return new Promise<Blob>((done, fail) => {
      const list = this.wanted.get(requested) ?? [];
      list.push({ done, fail });
      this.wanted.set(requested, list);
      this.flush();
    });
  }

  /// Markdown files dropped on the page, brought in as notes in `folder`
  /// (the desktop's `import_notes`): each a copy under its own name, or
  /// the next one free; the pictures and files dropped with them that
  /// they link to by name put in, and their links rewritten to find them.
  /// A link to a file not dropped stays as written: a browser hands the
  /// page only what was dropped. What came is said; what couldn't (not
  /// UTF-8, too big, empty) is said by name. The first note's key, to
  /// open; none if none came.
  async importNotes(folder: string, files: File[]): Promise<string | null> {
    const v = this.vault;
    if (!v) return null;
    const notes = files.filter((f) => isMarkdownName(f.name));
    const others = files.filter((f) => !isMarkdownName(f.name));
    // The files any of the notes name, put in once each.
    const brought = new Map<string, string>();
    const failed: [string, string][] = [];
    const read: [File, string][] = [];
    for (const f of notes) {
      if (f.size > import_most()) {
        failed.push([f.name, 'it’s too big to be a note']);
        continue;
      }
      try {
        read.push([f, new TextDecoder('utf-8', { fatal: true }).decode(await f.arrayBuffer())]);
      } catch {
        failed.push([f.name, 'it isn’t text Carnet can read (not UTF-8)']);
      }
    }
    const wanted = new Set(others.length ? read.flatMap(([, text]) => import_names(text)) : []);
    for (const f of others) {
      const name = f.name.toLowerCase();
      if (!wanted.has(name) || brought.has(name)) continue;
      if (this.vault !== v) return null;
      try {
        // As it is, as the desktop copies one a note brings: a photo too.
        const path = await this.putIn(v, () => v.file_free(f.name), new Uint8Array(await f.arrayBuffer()), `“${f.name}” is over 32 MB, too big to sync.`);
        brought.set(name, path);
      } catch (e) {
        failed.push([f.name, e instanceof Error ? e.message : String(e)]);
      }
    }
    if (this.vault !== v) return null;
    const came: string[] = [];
    const names = [...brought.keys()];
    const paths = [...brought.values()];
    // Look up names once per batch. Limit both the work between paints
    // and the extra copy of the text handed to wasm.
    for (let i = 0; i < read.length;) {
      if (i) await new Promise((resolve) => setTimeout(resolve, 0));
      if (this.vault !== v || this.removed) return null;
      const start = i;
      let bytes = 0;
      while (i < read.length && i - start < 100 && bytes < 2 * 1024 * 1024) bytes += read[i++][0].size;
      const batch = read.slice(start, i);
      const files = batch.map(([f]) => f.name);
      const results = v.import_notes(folder, files, batch.map(([, text]) => text), names, paths);
      results.forEach(([key, why]: [string | null, string], index: number) => {
        if (key) came.push(key);
        else failed.push([files[index], why]);
      });
    }
    if (came.length) {
      // Reader has no pending draft to replay. Keep the import before
      // opening it or saying it succeeded, even if we're offline.
      this.flush();
      const kept = await this.keepNow();
      if (this.vault !== v || this.removed) return null;
      this.refresh();
      if (kept) {
        const byKey = new Map(this.notes.map((n) => [n.key, n.title]));
        const said = importedWords(came.map((k) => byKey.get(k) ?? 'Untitled'), folder);
        if (said) this.say(said);
      }
    }
    const bad = notImportedWords(failed);
    if (bad && this.error !== SAVE_FAILED) this.error = bad;
    return came[0] ?? null;
  }

  /// The welcome note, asked for again (Settings' last button): the one
  /// nobody has written in, or a new one at the top, its shortcuts as this
  /// browser's system writes them. Its key, to open.
  addWelcome(): string | null {
    if (!this.vault) return null;
    const key = this.vault.add_welcome(/Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent));
    this.changed();
    return key;
  }

  private connect(retrying = false) {
    if (this.removed || (!this.join && !this.vault)) return;
    if (!this.join && !navigator.onLine) {
      this.wentOffline();
      return;
    }
    if (this.ws) {
      this.ws.close();
      this.vault?.disconnected();
    }
    this.status = 'Connecting…';
    const ws = new WebSocket(socketUrl());
    ws.binaryType = 'arraybuffer';
    this.ws = ws;
    ws.onopen = () => {
      if (this.ws !== ws) return;
      this.wait = 1000;
      this.updateSoon = null;
      this.vault?.connected();
      // A server outage can end without an 'online' event. Read the
      // queue once a retry connects, never on each failed attempt.
      if (retrying && this.vault) this.resumeSharedUploads();
    };
    ws.onmessage = (e) => {
      if (this.ws === ws && e.data instanceof ArrayBuffer) this.frame(new Uint8Array(e.data));
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.vault?.disconnected();
      // Words the server may or may not have kept: never shown.
      if (this.wordsWaiting) {
        this.wordsWaiting = null;
        this.error = 'The connection dropped before the server said it kept the new recovery code. Make one again once online.';
      }
      if (this.join) {
        this.joining = false;
        this.error ??= "Couldn't reach the server. Check the connection and try again.";
        this.dropJoin();
        return;
      }
      this.status = offlineStatus(navigator.onLine);
      clearTimeout(this.retryTimer);
      if (!navigator.onLine || !this.vault) return;
      this.retryTimer = setTimeout(() => this.connect(true), this.wait);
      this.wait = Math.min(this.wait * 2, 60_000);
    };
  }

  private flush() {
    // Words typed go to the server only once they're in what's kept here
    // (`held`): a reload then never makes them again beside the copy the
    // server sends back (pending.ts).
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      const out = this.join ? this.join.take_out() : this.held ? [] : this.vault?.take_out();
      for (const f of out ?? []) this.ws.send(f);
    }
    // After every edit and every frame: what the server isn't known to
    // keep yet.
    this.filesWaiting = this.vault?.files_waiting() ?? 0;
    this.filesHeld = this.vault?.files_held() ?? null;
    // What the server may not have, kept as it changes: after a reload,
    // before the server has said what it keeps, this is what knows.
    if (this.vault && !this.removed) void this.keepUnsent(this.vault);
  }

  private writingUnsent = Promise.resolve(true);
  private retryUnsent = false;
  private queuedUnsent = false;

  private keepUnsent(v: Vault): Promise<boolean> {
    const now = v.unsent(this.unsent);
    this.waiting = now.length;
    if (!this.retryUnsent && now.length === this.unsent.length && now.every((room, i) => room === this.unsent[i])) {
      return this.writingUnsent;
    }
    this.unsent = now;
    this.retryUnsent = false;
    // Keep at most one more write behind the one in flight. A reconnect
    // may acknowledge thousands of rooms while a single write is sealing.
    if (this.queuedUnsent) return this.writingUnsent;
    this.queuedUnsent = true;
    this.writingUnsent = this.writingUnsent.then(async () => {
      this.queuedUnsent = false;
      if (this.vault !== v) return false;
      const rooms = this.unsent;
      try {
        await sealed.put(UNSENT, new TextEncoder().encode(JSON.stringify(rooms)));
        return true;
      } catch (e) {
        if (this.vault === v && e instanceof db.Newer) {
          this.halt(e.message);
          return false;
        }
        if (this.vault === v && this.unsent === rooms) {
          this.retryUnsent = true;
          this.storageFailure();
        }
        return false;
      }
    });
    return this.writingUnsent;
  }

  private frame(bytes: Uint8Array) {
    if (this.join) {
      this.join.receive(bytes);
      this.flush();
      const failed = this.join.failed();
      if (failed && this.join.passkey_gone() && this.signingInWith) passkey.forget(this.signingInWith);
      if (failed) {
        this.error = sentence(failed);
        this.joining = false;
        this.dropJoin();
        this.ws?.close();
        return;
      }
      const me = this.join.identity();
      const challenge = this.join.challenge();
      if (me && challenge) {
        const fresh = this.join.is_new_account();
        this.dropJoin();
        this.vault = Vault.open(location.origin, me, deviceName(), new Uint8Array());
        void this.keepIdentity(this.vault);
        this.account = this.vault.account();
        this.vault.connected();
        this.vault.receive(challenge);
        this.flush();
        this.joining = false;
        this.linked = null;
        this.phase = 'ready';
        // Asked once it's in: that the browser not clear this site's
        // storage to make room (Safari, a site not installed).
        void navigator.storage?.persist?.();
        if (fresh) this.say('Your account is ready. In Settings, make recovery words, for when no device of yours is left.');
      }
      return;
    }
    const v = this.vault;
    if (!v) return;
    const ws = this.ws;
    v.receive(bytes);
    this.after(v);
    if (!this.vault || this.ws !== ws) return;
    const ready = v.ready();
    // Just logged in, with a screen waiting for the devices: asked now.
    if (ready && this.status !== 'Up to date' && this.wantDevices) {
      this.listDevices();
      this.listInvites();
    }
    this.status = ready ? 'Up to date' : 'Connecting…';
  }

  /// What a frame, or a file's transfer, left to do: frames sent, notes
  /// drawn again, what was said, files come, transfers begun.
  private after(v: Vault) {
    this.flush();
    if (v.has_changed()) this.lists.ask();
    for (const why of v.take_errors()) {
      this.error = sentence(why);
      // A passkey refused (one too many, say): not being added now.
      this.addingPasskey = false;
    }
    for (const said of JSON.parse(v.take_said()) as Said[]) this.said(said);
    if (!this.vault) return;
    this.recovery = v.recovery() ?? null;
    const features = ['passkeys', 'account-delete', 'passwords'].filter((f) => v.server_has(f));
    if (features.join() !== this.features.join()) this.features = features;
    for (const [id, data] of v.take_files() as [string, Uint8Array<ArrayBuffer>][]) {
      // Kept for offline: a file's id names its bytes, so a kept copy
      // never goes stale.
      void sealed.put(FILE + id, data).catch(() => {
        if (this.vault === v) this.say('Couldn’t keep this file offline. Check browser storage.');
      });
      const blob = new Blob([data]);
      for (const w of this.wanted.get(id) ?? []) w.done(blob);
      this.wanted.delete(id);
    }
    // Asked for and not come (the server hasn't it yet, say): the page
    // says so, and asks again when the notes change (pictures.ts).
    for (const id of v.take_missing()) {
      for (const w of this.wanted.get(id) ?? []) w.fail(new Error(NOT_ON_SERVER));
      this.wanted.delete(id);
    }
    for (const t of v.take_transfers() as Transfer[]) void this.transfer(v, t);
    // Files that can't go from here (a link to the storage not
    // followed): tried again a while on, in case that's mended.
    if (this.filesHeld) this.retryFiles();
  }

  /// The files waiting, offered again a while on: the wait doubles
  /// each time, until one goes.
  private retryFiles() {
    if (this.fileTimer !== undefined) return;
    this.fileTimer = setTimeout(() => {
      this.fileTimer = undefined;
      const v = this.vault;
      // Removed meanwhile: nothing goes now.
      if (!v || this.removed || !v.files_waiting()) return;
      v.retry_files();
      this.after(v);
    }, this.fileWait);
    this.fileWait = Math.min(this.fileWait * 2, FILE_RETRY_MOST);
  }

  /// A file put or fetched over HTTP, by the short-lived link the
  /// server gave (its sealed bytes only: they open only here). A fetch
  /// is read as it comes, and stopped past what a file may be.
  private async transfer(v: Vault, t: Transfer) {
    let bytes: Uint8Array | undefined;
    let error: string | undefined;
    try {
      const res = t.put
        ? await putFile(t.url, t.body)
        : await fetch(t.url, { cache: 'no-store' });
      if (!res.ok) error = `HTTP ${res.status}`;
      else if (!t.put) bytes = await capped(res, max_sealed());
    } catch (e) {
      // A put that got no answer at all while the server's socket is up:
      // the file storage is out of this browser's reach (one that
      // doesn't let pages of another host put to it, say). Said, as
      // offline isn't.
      const up = this.ws?.readyState === WebSocket.OPEN && navigator.onLine;
      error = t.put && up && e instanceof TypeError ? 'unreachable' : e instanceof Error ? e.message : String(e);
    }
    if (this.vault !== v) return;
    v.transferred(t.id, t.put, bytes, error);
    // Tried again a while on, quietly unless it's said why.
    if (t.put && error !== undefined) this.retryFiles();
    this.after(v);
  }

  private said(s: Said) {
    if ('devices' in s) this.devices = s.devices;
    else if ('usage' in s) {
      this.usage = s.usage;
      // Room again (a plan raised): the files held back are on their
      // way (notes.rs), and "full" goes.
      const u = s.usage;
      if (hasRoom(u) && this.error === FULL) this.error = null;
      if (!u.writable) this.readOnly = true;
    }
    else if ('password' in s) this.password = s.password;
    else if ('passwordSet' in s) {
      this.passwordSets++;
      this.listDevices();
    }
    else if ('passkeys' in s) this.passkeys = s.passkeys;
    else if ('passkeySet' in s) this.addingPasskey = false;
    else if ('writable' in s) {
      // Writable again (a plan renewed, a suspension lifted): the
      // read-only words go; what waited is on its way.
      this.readOnly = false;
      if (this.usage) this.usage = { ...this.usage, writable: true };
    } else if ('readOnly' in s) this.readOnly = true;
    else if ('invites' in s) this.invites = s.invites;
    else if ('code' in s) {
      this.code = s.code;
      this.paired = null;
    } else if ('paired' in s) {
      this.code = null;
      this.paired = s.paired;
      this.listDevices();
    } else if ('pairFailed' in s) {
      this.code = null;
      this.error = sentence(`Pairing ended: ${s.pairFailed}`);
    } else if ('recoverySet' in s) {
      this.words = this.wordsWaiting;
      this.wordsWaiting = null;
      // The list says the account has one now.
      this.listDevices();
    } else if ('moreToCome' in s) {
      // More notes new here than a login takes: connected again now, the
      // next login bringing the rest. The old socket's close is not a drop.
      this.wait = 1000;
      clearTimeout(this.retryTimer);
      this.connect();
    } else if ('rekeyed' in s) {
      // A device was removed: the new key kept at once, or a reload
      // would lose what it opens.
      if (this.vault) void this.keepIdentity(this.vault);
      this.devices = null;
      if (this.wantDevices) this.listDevices();
    } else if ('uploaded' in s) {
      // Keep the local path recoverable until its vault entry survives a
      // crash. The server having the bytes alone is not enough.
      const v = this.vault;
      const id = s.uploaded;
      if (v) void this.keepNow().then(async (saved) => {
        if (saved && this.vault === v) await this.uploads.sent(id, (path) => this.vault === v && v.file_id(path) === id);
      }).catch(() => {
        // Still listed: the next open will reconcile it.
      });
      this.fileWait = FILE_RETRY;
    } else if ('outdated' in s) {
      // Too old, this app or the server: nothing syncs until one is
      // updated. Or soon too old: it goes on, and Settings says so.
      if (s.syncing) this.updateSoon = s.outdated;
      else this.error = s.outdated;
    } else if ('removed' in s) {
      const why = this.deleting
        ? 'The account is deleted, with everything the server kept of it.'
        : s.account
          ? 'This account isn’t on the server any more: it was deleted, or removed by the server’s owner.'
          : 'This browser was removed from the account.';
      const deleting = this.deleting;
      this.deleting = false;
      void this.turnedAway(why, deleting);
    }
  }

  private refresh() {
    if (!this.vault) return;
    // What changed is all drawn now (and notes deleted forever elsewhere
    // forgotten first).
    this.vault.take_changed();
    this.notes = JSON.parse(this.vault.notes());
    this.folders = this.vault.folders();
    this.version++;
    // Pictures not found may be there now.
    dispatchEvent(new Event(NOTES_CHANGED));
    this.prune();
  }

  /// Files kept here that no note shows or links to any more, dropped,
  /// a while after the notes last changed.
  private prune() {
    clearTimeout(this.pruneTimer);
    this.pruneTimer = setTimeout(() => {
      const v = this.vault;
      if (!v) return;
      void this.uploads.withList(async (list) => {
        await this.tabs.exclusive(() => this.mergeDisk(v));
        const keys = await db.keys();
        if (this.vault !== v) return;
        const named = new Set(v.file_ids());
        for (const [, id] of list) named.add(id);
        const gone = keys.filter((k) => k.startsWith(FILE) && !named.has(k.slice(FILE.length)));
        if (gone.length) await db.delMany(gone);
      }).catch(() => {
        // If the upload list cannot be read, leave all copies alone.
      });
    }, 10_000);
  }

  /// Kept a moment after the last change, sealed.
  private save(after = 1500) {
    // An edit held back till it's kept (`held`): not put off by what
    // comes after it, notes coming in by the thousand say.
    const at = Date.now() + after;
    if (this.held && this.saveTimer !== undefined && this.saveAt <= at) return;
    clearTimeout(this.saveTimer);
    this.saveTimer = undefined;
    this.saveAt = at;
    this.saveTimer = setTimeout(() => {
      this.saveTimer = undefined;
      void this.keepSoon();
    }, after);
  }

  /// When the save waiting is due.
  private saveAt = 0;

  /// Saves begun, counted: a later one stops an earlier's slices.
  private saveTurn = 0;

  /// Kept, the docs changed since last kept made ready a few hundred at a
  /// time first, the page drawn between (`Vault::keep_some`): after ten
  /// thousand notes came, no one task does them all. Out of sight, all at
  /// once: a hidden page's timers wait a second or more each.
  private async keepSoon() {
    const v = this.vault;
    const turn = ++this.saveTurn;
    while (v && this.vault === v && turn === this.saveTurn && !document.hidden && v.keep_some(KEEP_AT_ONCE) > 0) {
      await new Promise((r) => setTimeout(r, 0));
    }
    if (turn === this.saveTurn) await this.keepNow();
  }

  /// Comes into the account by a code shown on another device.
  pair(code: string) {
    this.begin(() => Join.pair(code));
  }

  /// Comes in by an email and password set on another device.
  signIn(email: string, password: string) {
    this.begin(() => Join.password(location.origin, email, password));
  }

  /// Sets (or changes) the account's password: `passwordSets` counts up
  /// when it's done.
  setPassword(email: string, password: string): boolean {
    if (!this.vault) return false;
    this.error = null;
    try {
      this.vault.set_password(email, password);
    } catch (e) {
      this.error = e instanceof Error ? e.message : String(e);
      return false;
    }
    this.flush();
    return true;
  }

  /// The account's deletion, asked from here.
  private deleting = false;

  /// The whole account deleted: the server's goodbye takes this browser
  /// back to the first screen, saying so.
  deleteAccount() {
    if (!this.vault) return;
    this.deleting = true;
    this.vault.delete_account();
    this.flush();
  }

  dropPassword() {
    this.vault?.drop_password();
    this.flush();
  }

  /// A new passkey for the account, made here: the browser asks which
  /// passkey manager keeps it, and for a fingerprint, a face or a PIN. In
  /// the list once the server keeps it.
  async addPasskey() {
    if (!this.vault?.ready() || this.addingPasskey) return;
    this.error = null;
    this.addingPasskey = true;
    try {
      const have = (this.passkeys ?? []).map((p) => passkey.fromHex(p.credential)).filter((c) => c.length);
      const made = await passkey.make(new Uint8Array(this.vault.account_id()), `Carnet notes (${this.account})`, have);
      try {
        this.vault.add_passkey(numbered(`Passkey from ${deviceName()}`, (this.passkeys ?? []).map((p) => p.name)), made.credential, made.prf);
      } finally {
        made.prf.fill(0);
      }
      this.flush();
    } catch (e) {
      this.addingPasskey = false;
      this.error = sentence(e instanceof Error ? e.message : String(e));
    }
  }

  /// A passkey taken away: it lets no device in from now. The passkey
  /// manager is told, where the browser can.
  removePasskey(p: Passkey) {
    this.error = null;
    try {
      this.vault?.remove_passkey(p.id);
      this.flush();
      if (p.credential) passkey.forget(passkey.fromHex(p.credential));
    } catch (e) {
      this.error = sentence(e instanceof Error ? e.message : String(e));
    }
  }

  /// Comes into the account by a passkey made on another device (or this
  /// browser, before it forgot): the browser asks which.
  async signInWithPasskey() {
    this.error = null;
    this.joining = true;
    let used;
    try {
      used = await passkey.use();
    } catch (e) {
      this.joining = false;
      this.error = sentence(e instanceof Error ? e.message : String(e));
      return;
    }
    this.signingInWith = used.credential;
    this.begin(() => Join.passkey(location.origin, used.prf));
    // The wasm has its own copy, and wipes it once used.
    used.prf.fill(0);
  }

  /// Makes a new account by an invite: this browser its first device.
  enroll(code: string) {
    this.begin(() => Join.enroll(code));
  }

  /// Comes in by a code: an invite makes a new account, any other is
  /// from a device already in.
  enter(code: string) {
    if (invite_from(code)) this.enroll(code);
    else this.pair(code);
  }

  /// Comes into the account by the twelve words.
  recover(words: string) {
    this.begin(() => Join.recover(location.origin, words));
  }

  private finishSetup?: () => void;

  private begin(make: () => Join) {
    this.error = null;
    this.dropJoin();
    try {
      this.join = make();
    } catch (e) {
      this.error = e instanceof Error ? e.message : String(e);
      this.joining = false;
      return;
    }
    this.joining = true;
    const joining = this.join;
    void this.tabs.setup(async () => {
      const refused = await setupRefusal();
      if (this.join !== joining) return;
      if (refused) throw new Error(refused);
      await new Promise<void>((resolve) => {
        this.finishSetup = resolve;
        this.connect();
      });
      await this.writingIdentity;
    }).catch((error) => {
      if (this.join !== joining) return;
      this.dropJoin();
      this.joining = false;
      this.error = error instanceof Error ? error.message : 'Couldn’t connect. Try again.';
    });
  }

  html(key: string): string {
    return this.vault?.html(key) ?? '';
  }

  toggle(key: string, n: number) {
    if (this.vault?.toggle_task(key, n)) {
      this.flush();
      this.refresh();
      this.save();
    }
  }

  search(query: string): Set<string> {
    return new Set(this.vault?.search(query) ?? []);
  }

  /// Whether a picture of Carnet's the vault doesn't name may still be on
  /// its way here: the account's vault hasn't come yet this session.
  vaultPending(): boolean {
    return !!this.vault && !this.vault.vault_come();
  }

  /// Where a picture a note in `folder` shows is, as a path from the
  /// notes folder: its `src`, and whether an Obsidian embed names it.
  picturePath(folder: string, src: string, wiki: boolean): string | undefined {
    return this.vault?.picture_path(folder, src, wiki);
  }

  /// The picture at `path` (from the notes folder), as a URL to show:
  /// one kept while it's on screen, else made again from the copy kept
  /// for offline, else fetched. One put in here and not yet on the
  /// server (the vault names it once it is), from the copy kept here.
  async picture(path: string): Promise<string> {
    return this.pictures.get(path) ?? this.pictures.add(path, await this.file(path));
  }

  /// The account's devices, asked for (and again as they change, while
  /// a screen shows them).
  listDevices() {
    this.wantDevices = true;
    if (!this.vault?.ready()) return;
    this.vault.list_devices();
    this.vault.usage();
    this.flush();
  }

  /// Stops listing devices: the screen showing them closed.
  doneWithDevices() {
    this.wantDevices = false;
  }

  /// Takes another device out of the account, and every waiting invite
  /// with it: it had their codes.
  removeDevice(id: string) {
    this.error = null;
    try {
      const taken = this.vault?.remove_device(id) ?? false;
      this.flush();
      if (taken) {
        if (this.invite) this.invite = null;
        this.say('Waiting invites were taken back');
        this.save();
      }
    } catch (e) {
      this.error = sentence(e instanceof Error ? e.message : String(e));
    }
  }

  /// What this browser is called in the others' lists, changed: kept here,
  /// and told at once. A blank name gives it back the browser's own.
  async rename(name: string) {
    const chosen = name.split(/\s+/).filter(Boolean).join(' ').slice(0, 64);
    if (chosen) await sealed.put(NAME, new TextEncoder().encode(chosen));
    else await db.delMany([NAME]);
    this.vault?.rename(chosen || deviceName());
    this.flush();
  }

  /// Whether this account is the server's owner's, and if so its invites
  /// and the accounts: they come in `invites`.
  listInvites() {
    if (!this.vault?.ready()) return;
    this.vault.list_invites();
    this.flush();
  }

  /// A new invite, for someone's own account on this server: its code in
  /// `invite`, until put away.
  makeInvite() {
    this.error = null;
    this.invite = this.vault?.make_invite() ?? null;
    this.flush();
    // Its code is in the vault now: kept, so a reload still shows it.
    this.save();
  }

  inviteDone() {
    this.invite = null;
  }

  /// An invite not used yet, taken back.
  dropInvite(hash: string) {
    this.error = null;
    this.vault?.drop_invite(hash);
    if (this.invites?.waiting.some((w) => w.hash === hash && w.code === this.invite)) this.invite = null;
    this.flush();
    this.save();
  }

  /// Another person's account taken off the server, with all it keeps.
  removeAccount(id: string) {
    this.error = null;
    this.vault?.remove_account(id);
    this.flush();
  }

  /// Opens a pairing: the code comes in `code`.
  pairOpen() {
    this.error = null;
    this.paired = null;
    this.vault?.pair_open();
    this.flush();
  }

  pairCancel() {
    this.vault?.pair_cancel();
    this.flush();
    this.code = null;
  }

  /// Whether the account has a recovery code a new one would replace.
  hasRecovery(): boolean {
    return this.vault?.has_recovery() ?? false;
  }

  /// A new recovery code: its words in `words` once the server keeps it,
  /// until `wordsDone`.
  makeRecovery() {
    this.error = null;
    this.words = null;
    this.wordsWaiting = this.vault?.make_recovery() ?? null;
    this.flush();
  }

  wordsDone() {
    this.words = null;
  }

  /// Says `text` for a few seconds, with Undo if `undo` is given.
  say(text: string, undo: (() => void) | null = null) {
    this.notice = text;
    this.noticeUndo = undo;
    clearTimeout(this.noticeTimer);
    this.noticeTimer = setTimeout(() => {
      this.notice = null;
      this.noticeUndo = null;
    }, undo ? 6000 : 4000);
  }

  /// A note's Markdown and its version, for the editor.
  source(key: string): [string, string] | null {
    return (this.vault?.source(key) as [string, string] | undefined) ?? null;
  }

  /// `text`, typed from the note at `base`: sent, and the merged text and
  /// its version back.
  edit(key: string, base: string, text: string): [string, string] | null {
    const r = this.vault?.edit(key, base, text) as [string, string] | undefined;
    if (!r) return null;
    // Held until kept, kept soon (`flush`).
    this.held = ++this.edits;
    this.pending.sent(key, r[1], r[0]);
    // Its own card now, read alone; the whole list (ten thousand notes,
    // say) once typing pauses, not at each edit.
    const card = this.vault?.note(key);
    this.notes = withCard(this.notes, key, card ? (JSON.parse(card) as Note) : null);
    this.afterTyping.ask();
    this.save(KEEP_EDITS);
    return r;
  }

  /// A new note in `folder`: its key. It's sent with its first words.
  create(folder: string): string | null {
    return this.vault?.create(folder) ?? null;
  }

  /// A new note has no library card until its first words reach the vault.
  draftFolder(key: string): string | undefined {
    return this.vault?.draft_folder(key);
  }

  /// A new note left blank, dropped.
  discard(key: string) {
    this.vault?.discard(key);
  }

  /// The note to Deleted, or back, on every device.
  setTrashed(key: string, trashed: boolean): boolean {
    if (!this.vault?.set_trashed(key, trashed)) return false;
    this.flush();
    this.refresh();
    this.save();
    return true;
  }

  /// A note in Deleted, deleted forever: its history too, on every device,
  /// and the files only it showed or linked to.
  deleteForever(key: string): boolean {
    if (!this.vault?.delete_forever(key)) return false;
    this.flush();
    this.refresh();
    this.save();
    return true;
  }

  /// After a change to the vault made here: sent, drawn, kept.
  private changed() {
    this.flush();
    this.refresh();
    this.save();
  }

  /// A folder made, renamed or moved by `act` (the wasm's, which refuses
  /// with the reason in words): its path, or why not.
  private folderDone(act: (v: Vault) => string): FolderDone {
    if (!this.vault) return { why: 'the notes aren’t open' };
    try {
      const to = act(this.vault);
      this.changed();
      return { to };
    } catch (e) {
      return { why: e instanceof Error ? e.message : String(e) };
    }
  }

  /// A new folder named `name` inside `parent` ("" for the top), on every
  /// device.
  makeFolder(parent: string, name: string): FolderDone {
    return this.folderDone((v) => v.make_folder(parent, name));
  }

  /// `folder` renamed, its folders and notes with it.
  renameFolder(folder: string, name: string): FolderDone {
    return this.folderDone((v) => v.rename_folder(folder, name));
  }

  /// `folder` into `parent` ("" for the top), its folders and notes with
  /// it. Never into itself or a folder inside it (the vault's rule).
  moveFolder(folder: string, parent: string): FolderDone {
    return this.folderDone((v) => v.move_folder(folder, parent));
  }

  /// Where `folder` may go, as the vault's rule has it: "" (the top)
  /// first, unless it's there.
  folderTargets(folder: string): string[] {
    return this.vault?.folder_targets(folder) ?? [];
  }

  /// Whether `folder` has nothing in it: deleted outright, where any other
  /// goes to Deleted whole.
  folderIsBare(folder: string): boolean {
    return this.vault?.folder_is_bare(folder) ?? true;
  }

  /// `folder` and those inside it gone, their notes to Deleted: what went,
  /// for `putBackFolder`.
  deleteFolder(folder: string): FolderGone | null {
    if (!this.vault) return null;
    const gone = JSON.parse(this.vault.delete_folder(folder)) as FolderGone;
    this.changed();
    return gone;
  }

  /// A folder deleted, put back with its notes.
  putBackFolder(gone: FolderGone) {
    if (this.vault?.put_back_folder(gone.folders, gone.notes)) this.changed();
  }

  /// The note into `folder` ("" for the top), on every device.
  moveNote(key: string, folder: string): boolean {
    if (!this.vault?.move_note(key, folder)) return false;
    this.changed();
    return true;
  }

  /// The note pinned to the top of the list, or not, on every device.
  setPinned(key: string, pinned: boolean): boolean {
    if (!this.vault?.set_pinned(key, pinned)) return false;
    this.changed();
    return true;
  }

  /// A device change can refresh the identity while a snapshot is being
  /// saved. Serialize these writes and read the identity at write time.
  private writingIdentity = Promise.resolve(true);

  private keepIdentity(v: Vault): Promise<boolean> {
    this.writingIdentity = this.writingIdentity.then(async () => {
      if (this.vault !== v) return false;
      try {
        const write = async () => {
          const kept = await sealed.get(IDENTITY, true);
          if (this.vault !== v) return;
          if (!kept || v.can_update_identity(kept)) await sealed.put(IDENTITY, v.identity());
        };
        if (navigator.locks) await navigator.locks.request('carnet-identity', write);
        else await write();
        return this.vault === v;
      } catch (e) {
        if (this.vault === v) {
          if (e instanceof db.Newer) this.halt(e.message);
          else this.storageFailure();
        }
        return false;
      }
    });
    return this.writingIdentity;
  }

  /// Sealing is asynchronous. An old save must never finish after a newer
  /// one that already cleared the drafts. While one is in flight, take
  /// just one more snapshot, with everything typed until it can start.
  private keeping = Promise.resolve(true);
  private queued = false;

  keepNow(): Promise<boolean> {
    clearTimeout(this.saveTimer);
    this.saveTimer = undefined;
    const v = this.vault;
    if (!v) return Promise.resolve(false);
    if (!this.queued) {
      this.queued = true;
      const keep = () => {
        if (this.vault !== v) return false;
        this.queued = false;
        return this.tabs.exclusive(async () => {
          try {
            await this.mergeDisk(v);
            return await this.keepVault(v);
          } catch (e) {
            if (this.vault === v) {
              if (e instanceof db.Newer) this.halt(e.message);
              else this.storageFailure();
            }
            return false;
          }
        });
      };
      this.keeping = this.keeping.then(keep, keep);
    }
    return this.keeping;
  }

  private async keepVault(v: Vault): Promise<boolean> {
    // The words typed kept apart first, with the versions sent from them:
    // what's kept then never holds an edit they don't know was made.
    while (this.pending.busy()) await this.pending.settled();
    if (this.vault !== v) return false;
    if (this.removed) {
      // The merge may have deleted a note still awaiting its first save
      // here. Rescue its words under a fresh key.
      this.finishDrafts(v);
      // Only Web Locks distinguish a crashed tab's last journal from
      // another editor's live work.
      if (navigator.locks) await this.recoverTyped('removal');
      if (this.vault !== v) return false;
    }
    // Both taken now: the vault may be gone by the time the first is kept.
    // And the notes' versions with words kept apart, as they are in it.
    const state = v.save();
    // Removal can replay more drafts while this snapshot is sealing.
    // Consume only those already present in the captured state.
    const consumed = this.consumed.slice();
    const versions = this.pending.checkpoint((k) => v.source(k)?.[1] as string | undefined);
    const edits = this.edits;
    const release = () => {
      // The edits in what was kept go now; one made since, once it's kept.
      if (this.held && this.held <= edits) {
        this.held = 0;
        this.flush();
      }
    };
    try {
      // A reload must know which changes to offer for export, even if
      // this browser is removed before it can log back in.
      if (!await this.keepUnsent(v)) {
        if (this.vault === v) release();
        return false;
      }
      if (this.vault !== v) return false;
      this.revision = await sealed.snapshot(state, this.revision, () => [
        ...consumed,
        ...this.pending.included(versions).map((key) => this.draftPrefix + key),
      ]);
      this.consumed.splice(0, consumed.length);
      this.tabs.changed();
      if (this.vault !== v) return false;
      this.pending.kept(versions);
      release();
      if (!await this.keepIdentity(v)) return false;
      if (!this.pending.keys().length && !this.retryUnsent) this.storageRecovered();
      return true;
    } catch (e) {
      if (this.vault !== v) return false;
      // Not kept (storage refused): sent all the same; kept or not, the
      // server is where they're safe then.
      release();
      // A newer Carnet, in another tab, took the database on.
      if (e instanceof db.Newer) this.halt(e.message);
      else this.storageFailure();
      return false;
    }
  }

  /// What this browser keeps is a newer Carnet's: this page stops before
  /// it writes over any of it, and says to reload. The newer Carnet is
  /// what the service worker has, or is fetching now.
  private halt(why: string) {
    const ws = this.ws;
    this.ws = null;
    ws?.close();
    clearTimeout(this.saveTimer);
    this.saveTimer = undefined;
    clearTimeout(this.pruneTimer);
    clearTimeout(this.fileTimer);
    this.fileTimer = undefined;
    this.dropVault();
    this.error = why;
    this.phase = 'loading';
    void navigator.serviceWorker?.getRegistration().then((r) => r?.update()).catch(() => {});
  }

  history(key: string): Past[] {
    return JSON.parse(this.vault?.history(key) ?? '[]');
  }

  pastHtml(key: string, version: string): string {
    return this.vault?.past_html(key, version) ?? '';
  }

  /// The note made what it was at `version`, on every device.
  restore(key: string, version: string): boolean {
    if (!this.vault?.restore(key, version)) return false;
    this.flush();
    this.refresh();
    this.save();
    return true;
  }

  /// This browser leaves the account: taken out of it on the server, then
  /// its keys and its copy of the notes forgotten. The notes stay on the
  /// other devices.
  async forget() {
    if (this.vault?.ready()) {
      try {
        this.vault.remove_device(this.vault.device());
        this.flush();
        // A moment for the message to go before the socket closes.
        for (let i = 0; i < 20 && (this.ws?.bufferedAmount ?? 0) > 0; i++) await new Promise((r) => setTimeout(r, 50));
      } catch {
        // Offline: it is forgotten here all the same; the other devices
        // can remove it from their lists.
      }
    }
    await this.leave(null);
  }

  private finishDrafts(v: Vault) {
    this.consumed.push(...this.pending.finish(v).map((key) => this.draftPrefix + key));
  }

  /// A clean tab cannot tell whether another has edits in flight. A
  /// remote removal alone must never delete the shared database.
  private async turnedAway(why: string, deleting: boolean) {
    const v = this.vault;
    if (deleting) return this.leave(why);
    if (!v) return;
    const ws = this.ws;
    this.ws = null;
    ws?.close();
    // Close the editor first so its last half-second of typing reaches
    // the vault. A draft it couldn't send still belongs in the download.
    this.error = null;
    this.removed = why;
    this.checkingUnsent = true;
    // A suspended tab can hold a lock. Don't leave the screen stuck if
    // we cannot finish checking, or imply that nothing is waiting.
    const timeout = setTimeout(() => {
      if (this.vault !== v) return;
      this.error = CHECK_INCOMPLETE;
      this.checkingUnsent = false;
    }, 15_000);
    try {
      await this.checkUnsent(v);
    } catch {
      if (this.vault === v) this.error = CHECK_INCOMPLETE;
    } finally {
      clearTimeout(timeout);
      if (this.vault === v) this.checkingUnsent = false;
    }
  }

  private async checkUnsent(v: Vault) {
    await tick();
    await this.pending.settled();
    if (this.vault !== v) return;
    // Keep the download usable even if reading the shared snapshot fails.
    this.finishDrafts(v);
    await this.keepNow();
    if (this.vault !== v) return;
    // A closed tab can leave files in the browser's queue that this
    // page has never offered. The download needs every path, too.
    const list = await this.uploads.list().catch(() => null);
    if (this.vault !== v) return;
    if (this.error === CHECK_INCOMPLETE) this.error = null;
    if (!list) this.error = EXPORT_FAILED;
    // A failed storage read can stop keepNow before it counts the edits.
    const rooms = v.unsent(this.unsent);
    this.unsentCounts = { notes: v.unsent_notes_count(rooms), files: list?.length ?? v.files_waiting() };
  }

  /// The notes and files not sent, as one ZIP file, downloaded.
  async downloadUnsent() {
    const v = this.vault;
    if (!v) return;
    const paths: string[] = [];
    const files: Uint8Array[] = [];
    const list = await this.uploads.list().catch(() => null);
    if (this.vault !== v) return;
    // The ZIP includes the open vault's uploads even if storage fails.
    // Only fetch paths left by other tabs from the shared queue.
    const local = new Set(v.upload_paths());
    let incomplete = !list;
    for (const [path, id] of list ?? []) {
      if (local.has(path)) continue;
      const bytes = await sealed.get(FILE + id).catch(() => null);
      if (this.vault !== v) return;
      if (bytes && v.upload_id(bytes) === id) {
        paths.push(path);
        files.push(bytes);
      } else incomplete = true;
    }
    this.error = incomplete ? EXPORT_FAILED : null;
    const rooms = v.unsent(this.unsent);
    if (!local.size && !paths.length && !v.unsent_notes_count(rooms)) return;
    const zip = v.unsent_zip(rooms, paths, files);
    const url = URL.createObjectURL(new Blob([new Uint8Array(zip)], { type: 'application/zip' }));
    const a = document.createElement('a');
    a.href = url;
    a.download = 'Carnet notes not sent.zip';
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
  }

  /// Removed, and what wasn't sent dealt with: this browser forgotten.
  forgetRemoved() {
    if (!this.checkingUnsent) void this.leave(this.removed);
  }

  /// The vault let go of, its keys wiped from the wasm's memory.
  private dropVault() {
    this.storageRecovered();
    this.lists.cancel();
    this.afterTyping.cancel();
    const v = this.vault;
    this.vault = null;
    this.queued = false;
    this.held = 0;
    v?.free();
  }

  /// The joining let go of, likewise.
  private dropJoin() {
    this.finishSetup?.();
    this.finishSetup = undefined;
    const j = this.join;
    this.join = null;
    j?.free();
  }

  /// Everything kept here dropped, and back to the start: the database
  /// deleted whole, and the page's own settings in this browser.
  private async leave(why: string | null) {
    const ws = this.ws;
    this.ws = null;
    ws?.close();
    clearTimeout(this.retryTimer);
    clearTimeout(this.saveTimer);
    this.saveTimer = undefined;
    clearTimeout(this.pruneTimer);
    clearTimeout(this.fileTimer);
    this.fileTimer = undefined;
    this.fileWait = FILE_RETRY;
    this.dropVault();
    this.dropJoin();
    // A write still sealing its contents could otherwise reopen the
    // database after it has been forgotten.
    await this.keeping.catch(() => {});
    await this.writingUnsent;
    await this.writingIdentity;
    this.writingUnsent = Promise.resolve(true);
    this.retryUnsent = false;
    await this.pending.forget();
    try {
      await db.destroy();
    } catch {
      // Not deleted (the browser refused): every record cleared instead.
      await db.clear().catch(() => {});
    }
    this.revision = undefined;
    this.consumed = [];
    sealed.drop();
    try {
      for (const k of Object.keys(localStorage)) if (k.startsWith('carnet.')) localStorage.removeItem(k);
    } catch {
      // No storage to clear: a private window, storage refused.
    }
    this.unsent = [];
    this.waiting = 0;
    this.removed = null;
    this.unsentCounts = { notes: 0, files: 0 };
    this.filesWaiting = 0;
    this.filesHeld = null;
    for (const list of this.wanted.values()) {
      for (const w of list) w.fail(new Error('not open'));
    }
    this.wanted.clear();
    this.pictures.clear();
    this.notes = [];
    this.recovered = new Map();
    this.folders = [];
    this.devices = null;
    this.passkeys = null;
    this.addingPasskey = false;
    this.invites = null;
    this.invite = null;
    this.code = null;
    this.words = null;
    this.wordsWaiting = null;
    this.recovery = null;
    this.usage = null;
    this.readOnly = false;
    this.status = '';
    this.error = why;
    this.phase = 'setup';
  }
}

export const sync = new Sync();

/// A list kept as JSON, sealed; none for one not kept, or not a list.
function readList(kept: Uint8Array | null): string[] {
  try {
    const v = kept ? JSON.parse(new TextDecoder().decode(kept)) : [];
    return Array.isArray(v) ? v.filter((x) => typeof x === 'string') : [];
  } catch {
    return [];
  }
}

/// The files put in here and not yet on the server (`UPLOADS`). Kept
/// unsealed by an earlier Carnet: read once, and sealed.
async function readUploads(): Promise<Entry[]> {
  const kept = await sealed.get(UPLOADS);
  const before: unknown = kept ? JSON.parse(new TextDecoder().decode(kept)) : await db.get<unknown>(UPLOADS);
  if (before === undefined) return [];
  if (!Array.isArray(before) || !before.every((e) => Array.isArray(e) && typeof e[0] === 'string' && typeof e[1] === 'string')) {
    throw new Error('Couldn’t read the saved attachment list.');
  }
  // A legacy list remains usable when storage refuses its migration.
  if (!kept) await setUploads(before).catch((e) => { if (e instanceof db.Newer) throw e; });
  return before;
}

const uploadBytes = (list: Entry[]) => new TextEncoder().encode(JSON.stringify(list));
const setUploads = (list: Entry[]) => sealed.put(UPLOADS, uploadBytes(list));

/// An answer's body, read as it comes, refused past `most` bytes: by its
/// stated length before any is read, else as soon as it goes past.
async function capped(res: Response, most: number): Promise<Uint8Array> {
  const said = Number(res.headers.get('Content-Length'));
  if (said > most) {
    void res.body?.cancel();
    throw new Error('an answer past what a file may be');
  }
  if (!res.body) return new Uint8Array(await res.arrayBuffer());
  const reader = res.body.getReader();
  const parts: Uint8Array[] = [];
  let got = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    got += value.length;
    if (got > most) {
      void reader.cancel();
      throw new Error('an answer past what a file may be');
    }
    parts.push(value);
  }
  const out = new Uint8Array(got);
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

/// `path`, from the notes folder, as a note in `folder` links it.
const fromFolder = (folder: string, path: string) => '../'.repeat(folder ? folder.split('/').length : 0) + path;

/// What this browser is called: the name it was given, or its own.
async function myName(): Promise<string> {
  const kept = await sealed.get(NAME);
  return kept ? new TextDecoder().decode(kept) : deviceName();
}

/// A picture file as the desktop takes it. PNG, GIF, WebP and SVG (a
/// screenshot, a drawing) go as they are. A photo (JPEG, or an iPhone's
/// HEIC) is drawn again: the right way up, at most `PHOTO` pixels on its
/// long side, and with nothing the camera wrote in it, such as where it
/// was taken.
async function pictureFile(file: File): Promise<{ bytes: Uint8Array<ArrayBuffer>; ext: string; type: string }> {
  const kept: Record<string, string> = { 'image/png': 'png', 'image/gif': 'gif', 'image/webp': 'webp', 'image/svg+xml': 'svg' };
  const ext = kept[file.type];
  if (ext) return { bytes: new Uint8Array(await file.arrayBuffer()), ext, type: file.type };
  let img: ImageBitmap;
  try {
    img = await createImageBitmap(file, { imageOrientation: 'from-image' });
  } catch (e) {
    // One this browser can't draw (an iPhone's HEIC outside Safari, a
    // TIFF): as it is, as the desktop keeps one off a Mac, and shown
    // where it can be (pictures.ts says where it can't).
    const own = /\.([a-z0-9]+)$/i.exec(file.name)?.[1]?.toLowerCase();
    if (!own) throw e;
    return { bytes: new Uint8Array(await file.arrayBuffer()), ext: own, type: file.type };
  }
  const k = Math.min(1, PHOTO / Math.max(img.width, img.height));
  const canvas = document.createElement('canvas');
  canvas.width = Math.round(img.width * k);
  canvas.height = Math.round(img.height * k);
  const g = canvas.getContext('2d')!;
  g.imageSmoothingQuality = 'high';
  g.drawImage(img, 0, 0, canvas.width, canvas.height);
  img.close();
  const blob = await new Promise<Blob | null>((ok) => canvas.toBlob(ok, 'image/jpeg', 0.88));
  if (!blob) throw new Error('That picture couldn’t be read.');
  return { bytes: new Uint8Array(await blob.arrayBuffer()), ext: 'jpg', type: 'image/jpeg' };
}

/// A photo's long side at most, in pixels: sharp across a wide window on
/// a high-density screen.
const PHOTO = 2560;
