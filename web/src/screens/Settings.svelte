<script lang="ts">
  // This browser and the account's devices, as the desktop's Settings →
  // Sync has them: who's in, letting one more in, the recovery words, the
  // passkeys, and leaving. On the server owner's account, invites and the
  // accounts too. Last of all, the getting-started note, given back.
  import { onDestroy, onMount, tick } from 'svelte';
  import { sync } from '../lib/sync.svelte';
  import { ago, dateWords, left } from '../lib/time';
  import Icon from '../lib/Icon.svelte';
  import { pair_link, password_fault, qr_svg } from '../wasm/carnet_web.js';
  import { inviteSteps, joinedSaid, recoveryShown, waysBack } from '../lib/words';
  import { checkSpelling, onSpellingChange, setCheckSpelling } from '../lib/editor/spelling';
  import { LINK_OPENS, linkOpen, linkOpenWords, setLinkOpen, type LinkOpen } from '../lib/editor/links';
  import {
    DIVIDERS,
    DIVIDER_NAMES,
    FALLBACK,
    TEXT_MOST,
    divider,
    dividerPicture,
    dividerText,
    ornament,
    pictureFrom,
    setDivider,
    setDividerPicture,
    setDividerText,
    svgSize,
    type Divider,
  } from '../lib/divider';

  let { back, open }: { back: (() => void) | null; open: (key: string) => void } = $props();

  /// The getting-started note, as the desktop's Settings gives it back:
  /// the welcome nobody has written in, or a new one, opened (and these
  /// settings left for it).
  function welcome() {
    const key = sync.addWelcome();
    if (key) open(key);
  }
  /// The device whose removal is asked to be confirmed.
  let removing = $state<string | null>(null);
  /// The account whose removal is asked to be confirmed.
  let removingAccount = $state<string | null>(null);
  /// The passkey whose removal is asked to be confirmed.
  let removingPasskey = $state<string | null>(null);
  /// Making a recovery code asked once, where it would replace one.
  let replacingWords = $state(false);
  /// The most passkeys an account has (`passkey::MAX`).
  const MAX_PASSKEYS = 20;
  /// Which part of the page last asked the server for something: its
  /// error is said there, by what was pressed, not at the foot of the page.
  type Part = 'name' | 'devices' | 'pair' | 'recovery' | 'passkeys' | 'password' | 'invites' | 'accounts' | 'account';
  let errorAt = $state<Part | null>(null);
  /// `f`, its error said by part `at`.
  const from = (at: Part, f: () => void) => () => {
    errorAt = at;
    f();
  };
  /// The password's fault, said by its field before anything is sent.
  let pwFault = $state<string | null>(null);
  /// This browser's name, as typed while it's being changed.
  let naming = $state<string | null>(null);

  let spelling = $state(checkSpelling());
  onMount(() => onSpellingChange(() => { spelling = checkSpelling(); }));

  /// How links open while a note is written in (links.ts), kept here.
  let opensWith = $state<LinkOpen>(linkOpen());
  const openWith = (h: LinkOpen) => {
    setLinkOpen(h);
    opensWith = h;
  };

  /// How dividers are drawn (divider.ts), kept here, and the reader's own
  /// words and picture, kept whichever is chosen.
  let dividerWay = $state<Divider>(divider());
  let ownWords = $state(dividerText());
  let ownPicture = $state(dividerPicture());
  /// What became of a picture picked, said under its button until the next.
  let pictureSaid = $state<string | null>(null);
  let picker: HTMLInputElement | undefined = $state();
  let wordsField: HTMLInputElement | undefined = $state();

  /// A way chosen, as the desktop's tiles choose: a picture of the
  /// reader's own with none kept yet is asked for first, and chosen once
  /// it is; words of their own with none typed, the keyboard where they go.
  async function chooseDivider(d: Divider) {
    if (d === 'picture' && !ownPicture) {
      picker?.click();
      return;
    }
    setDivider(d);
    dividerWay = d;
    if (d === 'text' && !ownWords.trim()) {
      await tick();
      wordsField?.focus();
    }
  }

  function typeWords(e: Event) {
    setDividerText((e.currentTarget as HTMLInputElement).value);
    ownWords = dividerText();
  }

  /// A picture picked: kept as small as a divider can use, and chosen.
  /// One the browser can't read leaves dividers as they were.
  async function pickPicture(e: Event) {
    const input = e.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = '';
    if (!file) return;
    pictureSaid = null;
    try {
      const p = await pictureFrom(file);
      if (!setDividerPicture(p)) pictureSaid = 'Too big for this browser to keep: dividers show it until this page is closed.';
      ownPicture = p;
      dividerWay = 'picture';
    } catch {
      pictureSaid = `${file.name} can’t be shown as a picture here: dividers stay as they were.`;
    }
  }

  /// An ornament's tile: as on the page, or smaller where it wouldn't fit.
  function ornamentTile(d: Divider) {
    const svg = ornament(d);
    const { w, h } = svgSize(svg) ?? { w: 24, h: 4 };
    const k = Math.min(1, 56 / w);
    return { svg, w: w * k, h: h * k };
  }

  /// The name selected as the field opens: typing replaces it.
  const selected = (input: HTMLInputElement) => input.select();

  function saveName() {
    if (naming === null) return;
    errorAt = 'name';
    void sync.rename(naming);
    naming = null;
  }
  let forgetting = $state(false);
  const online = $derived(sync.status === 'Up to date');
  const installed = matchMedia('(display-mode: standalone)').matches || (navigator as { standalone?: boolean }).standalone === true;
  const ios = /iPhone|iPad/.test(navigator.userAgent);
  const qr = $derived.by(() => {
    if (!sync.code) return '';
    const link = pair_link(location.origin, sync.code);
    return link ? (qr_svg(link) ?? '') : '';
  });

  onMount(() => {
    sync.listDevices();
    // Used elsewhere since: asked afresh each time, the last list shown
    // until the answer comes, as the devices' is. Emptied, the owner's
    // invites went and "Delete the account" showed for a moment, the page
    // moving under it (the desktop's Settings did the same).
    sync.listInvites();
  });
  onDestroy(() => {
    sync.doneWithDevices();
    if (sync.code) sync.pairCancel();
    sync.wordsDone();
    sync.inviteDone();
    // "A new device is in", seen: not said again next time.
    if (joinedSaid(sync.paired, sync.devices)) sync.paired = null;
  });

  function account(a: { devices: number; seen: number }) {
    const devices = a.devices === 1 ? '1 device' : `${a.devices} devices`;
    return `${devices}, ${a.seen ? `last seen ${ago(a.seen)}` : 'not seen yet'}`;
  }

  /// Bytes as people say them: "340 KB", "1.2 GB".
  function size(n: number) {
    if (n < 1000) return `${n} bytes`;
    const units = ['KB', 'MB', 'GB', 'TB'];
    let v = n / 1000;
    let u = 0;
    while (v >= 1000 && u < units.length - 1) {
      v /= 1000;
      u++;
    }
    return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[u]}`;
  }

  const space = $derived.by(() => {
    const u = sync.usage;
    if (!u) return null;
    const kept = size(u.notes + u.files);
    let line = u.limit === null ? `${kept} kept on the server` : `${kept} of ${size(u.limit)} used`;
    if (u.plan) {
      line += ` · ${u.plan}`;
      const until = u.until ? dateWords(u.until) : null;
      if (until) line += `, until ${until}`;
    }
    const used = u.notes + u.files;
    const over = u.limit === null ? '' : used > u.limit ? `Over this plan’s ${size(u.limit)}` : used === u.limit ? `Reached this plan’s ${size(u.limit)}` : '';
    return { line, writable: u.writable, over };
  });

  /// The password being set: its fields; asked to take it away.
  let pw = $state<{ email: string; password: string } | null>(null);
  /// Its letters shown, by the eye in the field; hidden again for the next.
  let showPw = $state(false);
  $effect(() => {
    if (pw === null) showPw = false;
  });
  let saving = $state(false);
  let dropping = $state(false);
  let deletingAccount = $state(false);
  // Set: the fields go, and the list says the email.
  let sets = sync.passwordSets;
  $effect(() => {
    if (sync.passwordSets !== sets) {
      sets = sync.passwordSets;
      pw = null;
      saving = false;
    }
  });
  // Refused (an email taken, say): try again.
  $effect(() => {
    if (sync.error) saving = false;
  });

  /// The password set, once it's fit to be: else why not, by its field.
  function savePassword() {
    if (!pw) return;
    const email = sync.password?.only ?? pw.email;
    errorAt = 'password';
    sync.error = null;
    pwFault = password_fault(email, pw.password) ?? null;
    if (pwFault) return;
    if (sync.setPassword(email, pw.password)) saving = true;
  }
  // Typed again: the fault said goes.
  $effect(() => {
    void [pw?.password, pw?.email];
    pwFault = null;
  });

  function seen(d: { you: boolean; seen: number; online?: boolean }) {
    if (d.you) return 'This browser';
    // Logged in now: not the time its session began. (Offline here, the
    // list is an old one: it can't say who's online now.)
    if (d.online && online) return 'Online now';
    if (!d.seen) return 'Not seen since it came in';
    return `Last seen ${ago(d.seen)}`;
  }
</script>

{#snippet said(at: Part)}
  {#if sync.error && errorAt === at}
    <p class="row said-here" role="alert"><Icon name="warning" size={16} /> {sync.error}</p>
  {/if}
{/snippet}

<article>
  <header>
    {#if back}
      <button class="back" onclick={back} aria-label="All notes"><Icon name="back" size={22} /></button>
    {/if}
    <h1>Settings</h1>
  </header>

  <div class="body">
    {#if sync.updateSoon}
      <p class="row danger"><Icon name="warning" size={16} /> {sync.updateSoon}</p>
    {/if}
    {#if space}
      <p class="row quiet"><Icon name="cloud" size={16} /> {space.line}</p>
    {/if}
    <!-- Read only: said here, and only here (not again as an error). -->
    {#if sync.readOnly || (space && !space.writable)}
      <p class="row danger"><Icon name="warning" size={16} /> Read only for now: what’s written here stays here, and syncs once the account can write again.</p>
    {:else if space?.over}
      <!-- The server takes no new file at or over the limit; notes'
           text it always takes. -->
      <p class="row warn"><Icon name="warning" size={16} /> {space.over}: new files stay on this device until there’s room. Notes still sync.</p>
    {/if}
    <h2>Devices</h2>
    <section>
      {#if sync.devices === null}
        <p class="row quiet"><Icon name="clock" size={16} /> {online ? 'Listing this account’s devices…' : 'The list comes once this browser is online.'}</p>
      {:else}
        {#each sync.devices as d (d.id)}
          {#if d.you && naming !== null}
            <form class="row naming" onsubmit={(e) => { e.preventDefault(); saveName(); }}>
              <Icon name="device" size={20} />
              <!-- svelte-ignore a11y_autofocus -->
              <input bind:value={naming} use:selected maxlength="64" aria-label="What this browser is called" placeholder="What this browser is called" autofocus />
              <button type="button" class="pill" onclick={() => (naming = null)}>Cancel</button>
              <button class="pill primary" disabled={!online}>Save</button>
            </form>
          {:else}
          <div class="row">
            <Icon name="device" size={20} />
            <div class="text">
              <b>{d.name ?? 'A device not yet named'}</b>
              <!-- Its id, short: two devices of one name told apart. -->
              <span>{seen(d)} · <span class="id">{d.id.slice(0, 6)}</span></span>
            </div>
            {#if d.you}
              <button class="pill" disabled={!online} onclick={() => (naming = d.name ?? '')}>Rename</button>
            {:else if removing !== d.id}
              <button class="pill" disabled={!online} onclick={() => (removing = d.id)}>Remove</button>
            {/if}
          </div>
          {/if}
          {#if removing === d.id}
            <div class="confirm">
              <p>Removed, it can’t sync, nor read anything written from now on. Its own copy of the notes stays on it.</p>
              <div class="buttons">
                <button class="pill" onclick={() => (removing = null)}>Cancel</button>
                <button class="pill danger" disabled={!online} onclick={from('devices', () => { sync.removeDevice(d.id); removing = null; })}>Yes, remove</button>
              </div>
            </div>
          {/if}
        {/each}
      {/if}
      {@render said('name')}
      {@render said('devices')}

      <div class="row rule">
        <Icon name="scan" size={20} />
        <div class="text">
          <b>Add a device</b>
          <span>Show a code here, then scan it with the new device’s camera, or type it there. It works once.</span>
        </div>
        {#if sync.code}
          <button class="pill" onclick={() => sync.pairCancel()}>Cancel</button>
        {:else}
          <button class="pill" disabled={!online} onclick={from('pair', () => sync.pairOpen())}>Show a code</button>
        {/if}
      </div>
      {#if sync.code}
        <div class="code">
          <div class="qr" role="img" aria-label="The code as a QR code">{@html qr}</div>
          <p class="digits" aria-label="Pairing code">{sync.code}</p>
        </div>
      {:else if joinedSaid(sync.paired, sync.devices)}
        <p class="row ok" role="status"><Icon name="check" size={16} /> A new device is in: it’s in the list above.</p>
      {/if}
      {@render said('pair')}

      <!-- Only by the server's answer about this browser's own account:
           not before it, nor once the server turned this browser away. -->
      {#if recoveryShown(sync.recovery, !!sync.words, !!sync.wordsWaiting)}
        <div class="row rule">
          <Icon name="key" size={20} />
          <div class="text">
            <b>Recovery code</b>
            {#if sync.recovery}
              <span>This account has one: twelve words that let a new device in when none of yours is left. A new one replaces it.</span>
            {:else}
              <span>Twelve words that let a new device in when none of yours is left.</span>
            {/if}
          </div>
          {#if sync.words}
            <button class="pill primary" onclick={() => sync.wordsDone()}>Done</button>
          {:else if sync.wordsWaiting}
            <button class="pill" disabled>Making one…</button>
          {:else if !replacingWords}
            <button class="pill" disabled={!online} onclick={from('recovery', () => (sync.hasRecovery() ? (replacingWords = true) : sync.makeRecovery()))}>{sync.recovery ? 'Replace' : 'Make one'}</button>
          {/if}
        </div>
        {#if replacingWords}
          <div class="confirm">
            <p>Replace the recovery code? The words you have now will stop working.</p>
            <div class="buttons">
              <button class="pill" onclick={() => (replacingWords = false)}>Cancel</button>
              <button class="pill danger" disabled={!online} onclick={from('recovery', () => { sync.makeRecovery(); replacingWords = false; })}>Yes, replace</button>
            </div>
          </div>
        {/if}
      {/if}
      {#if sync.words}
        <div class="words">
          <ol aria-label="Recovery words">
            {#each sync.words.split(' ') as w, i (i)}
              <li><span>{i + 1}</span>{w}</li>
            {/each}
          </ol>
          <p>Write them down and keep them somewhere safe: they are shown this once, and kept nowhere on this browser. A new code replaces this one.</p>
        </div>
      {/if}
      {@render said('recovery')}
    </section>

    {#if sync.passkeys !== null && sync.features.includes('passkeys')}
      <h2>Passkeys</h2>
      <section>
        {#each sync.passkeys as p, i (p.id)}
          <div class="row" class:rule={i > 0}>
            <Icon name="passkey" size={20} />
            <div class="text">
              <b>{p.name ?? 'A passkey'}</b>
              <span>{p.made ? `Added ${ago(p.made)}` : 'Signs a browser in to this account'}</span>
            </div>
            {#if removingPasskey !== p.id}
              <button class="pill" disabled={!online} onclick={() => (removingPasskey = p.id)}>Remove</button>
            {/if}
          </div>
          {#if removingPasskey === p.id}
            <div class="confirm">
              <p>It can’t sign in to this account any more; devices it let in stay in. It stays in the passkey manager that keeps it until you delete it there.</p>
              <div class="buttons">
                <button class="pill" onclick={() => (removingPasskey = null)}>Cancel</button>
                <button class="pill danger" disabled={!online} onclick={from('passkeys', () => { sync.removePasskey(p); removingPasskey = null; })}>Yes, remove</button>
              </div>
            </div>
          {/if}
        {/each}
        <div class="row" class:rule={sync.passkeys.length > 0}>
          <Icon name={sync.passkeySupport === 'no' ? 'warning' : 'plus'} size={20} />
          <div class="text">
            <b>Add a passkey</b>
            {#if sync.passkeySupport === 'no'}
              <span>This browser can’t make passkeys Carnet can use. Chrome, Edge, Safari 18 and Firefox can.</span>
            {:else if sync.passkeys.length >= MAX_PASSKEYS}
              <span>Twenty at most: remove one to add another.</span>
            {:else}
              <span>Then a new browser comes in with your face, fingerprint or phone, instead of a code.</span>
            {/if}
          </div>
          {#if sync.passkeySupport !== 'no'}
            <button class="pill" disabled={!online || sync.addingPasskey || sync.passkeys.length >= MAX_PASSKEYS} onclick={from('passkeys', () => sync.addPasskey())}>
              {sync.addingPasskey ? 'Adding…' : 'Add'}
            </button>
          {/if}
        </div>
        {@render said('passkeys')}
      </section>
    {/if}

    {#if sync.password?.allowed}
      <h2>Email and password</h2>
      <section>
        {#if pw === null}
          <div class="row">
            <Icon name="key" size={20} />
            <div class="text">
              {#if sync.password.id}
                <b>{sync.password.id}</b>
                <span>A new device, or a browser, can come in with this email and the password.</span>
              {:else}
                <b>No password</b>
                {#if sync.password.only}
                  <span>Set one, and a new device can come in with {sync.password.only} and it, instead of a code.</span>
                {:else}
                  <span>Set one, and a new device can come in with your email and it, instead of a code.</span>
                {/if}
              {/if}
            </div>
            {#if sync.password.id && !dropping}
              <button class="pill" disabled={!online} onclick={() => (dropping = true)}>Take away</button>
              <button class="pill" disabled={!online} onclick={() => (pw = { email: sync.password?.only ?? sync.password?.id ?? '', password: '' })}>Change</button>
            {:else if !sync.password.id}
              <button class="pill" disabled={!online} onclick={() => (pw = { email: sync.password?.only ?? '', password: '' })}>Set one</button>
            {/if}
          </div>
          {#if dropping}
            <div class="confirm">
              <p>Then only a code from a device, or the recovery words, let a new device in.</p>
              <div class="buttons">
                <button class="pill" onclick={() => (dropping = false)}>Cancel</button>
                <button class="pill danger" disabled={!online} onclick={from('password', () => { sync.dropPassword(); dropping = false; })}>Yes, take it away</button>
              </div>
            </div>
          {/if}
          {@render said('password')}
        {:else}
          <form class="row naming password" onsubmit={(e) => { e.preventDefault(); savePassword(); }}>
            <Icon name="key" size={20} />
            {#if sync.password.only}
              <!-- The service holds passwords to the email signed up with:
                   shown, not asked (and named for the browser's keychain). -->
              <input value={sync.password.only} type="email" autocomplete="username" aria-label="Email" readonly />
            {:else}
              <!-- svelte-ignore a11y_autofocus -->
              <input bind:value={pw.email} type="email" autocomplete="username" placeholder="you@example.com" aria-label="Email" autofocus />
            {/if}
            <!-- An eye inside its right end shows the letters, or hides them. -->
            <span class="pw">
              <!-- svelte-ignore a11y_autofocus -->
              <input bind:value={pw.password} type={showPw ? 'text' : 'password'} autocomplete="new-password" placeholder="10 letters or more" aria-label="New password" autofocus={!!sync.password.only} />
              <button type="button" class="eye" onclick={() => (showPw = !showPw)} aria-label={showPw ? 'Hide password' : 'Show password'} title={showPw ? 'Hide password' : 'Show password'}>
                <Icon name={showPw ? 'eye-off' : 'eye'} size={18} />
              </button>
            </span>
            <button type="button" class="pill" onclick={() => (pw = null)}>Cancel</button>
            <button class="pill primary" disabled={!online || saving || !(sync.password?.only ?? pw.email).trim() || !pw.password}>{saving ? 'Saving…' : 'Save'}</button>
          </form>
          {#if pwFault}
            <p class="row said-here" role="alert"><Icon name="warning" size={16} /> {pwFault}</p>
          {:else}
            {@render said('password')}
          {/if}
          {#if sync.password.only}
            <p class="row quiet">On this service, the password signs in with the email you signed up with.</p>
          {/if}
          <p class="row quiet">The password never leaves this browser: the server can’t read it, nor reset it. Keep the recovery words too.</p>
        {/if}
      </section>
    {/if}

    {#if sync.invites?.owner}
      <h2>Invites</h2>
      <section>
        <div class="row">
          <Icon name="plus" size={20} />
          <div class="text">
            <b>Invite someone</b>
            <span>An invite makes a new account on this server, for someone else’s own notes. It works once, within a week.</span>
          </div>
          {#if sync.invite}
            <button class="pill primary" onclick={() => sync.inviteDone()}>Done</button>
          {:else}
            <button class="pill" disabled={!online} onclick={from('invites', () => sync.makeInvite())}>Make an invite</button>
          {/if}
        </div>
        {#if sync.invite}
          <div class="invite">
            <p class="digits" aria-label="Invite code">{sync.invite}</p>
            <p>{inviteSteps(location.origin, sync.invite)}</p>
          </div>
        {/if}
        {#each sync.invites.waiting as w (w.hash)}
          <div class="row rule">
            <Icon name="clock" size={20} />
            <div class="text">
              <b class:code-text={w.code}>{w.code ?? 'An invite'}</b>
              <span>Not used yet · {left(w.until)}</span>
            </div>
            <button class="pill" disabled={!online} onclick={from('invites', () => sync.dropInvite(w.hash))}>Take back</button>
          </div>
        {/each}
        {@render said('invites')}
      </section>
      {#if sync.invites.accounts.some((a) => !a.you)}
        <h2>Other accounts on this server</h2>
        <section>
          {#each sync.invites.accounts.filter((a) => !a.you) as a, i (a.id)}
            <div class="row" class:rule={i > 0}>
              <Icon name="person" size={20} />
              <div class="text">
                <b>An account</b>
                <span>{account(a)} · <span class="id">{a.id.slice(0, 6)}</span></span>
              </div>
              {#if removingAccount !== a.id}
                <button class="pill" disabled={!online} onclick={() => (removingAccount = a.id)}>Remove</button>
              {/if}
            </div>
            {#if removingAccount === a.id}
              <div class="confirm">
                <p>Everything it keeps on this server goes: its notes there, its files, its devices’ way in. What’s on their devices stays.</p>
                <div class="buttons">
                  <button class="pill" onclick={() => (removingAccount = null)}>Cancel</button>
                  <button class="pill danger" disabled={!online} onclick={from('accounts', () => { sync.removeAccount(a.id); removingAccount = null; })}>Yes, remove</button>
                </div>
              </div>
            {/if}
          {/each}
          {@render said('accounts')}
        </section>
      {/if}
    {/if}

    <h2>Writing</h2>
    <section>
      <div class="row choose">
        <Icon name="edit" size={20} />
        <div class="text">
          <b id="check-spelling">Check spelling</b>
          <span>Use the browser’s spelling checker in notes and table cells</span>
        </div>
        <div class="segmented" role="radiogroup" aria-labelledby="check-spelling">
          {#each [false, true] as on (on)}
            <button role="radio" aria-checked={spelling === on} class:on={spelling === on} onclick={() => setCheckSpelling(on)}>{on ? 'On' : 'Off'}</button>
          {/each}
        </div>
      </div>
      <div class="row choose">
        <Icon name="link" size={20} />
        <div class="text">
          <b id="opens-with">Open links with</b>
          <span>How a link in a note opens while you write</span>
        </div>
        <div class="segmented" role="radiogroup" aria-labelledby="opens-with">
          {#each LINK_OPENS as h (h)}
            <button role="radio" aria-checked={opensWith === h} class:on={opensWith === h} onclick={() => openWith(h)}>{linkOpenWords(h)}</button>
          {/each}
        </div>
      </div>
      <!-- Each way drawn as a divider would be, the chosen one ringed, as
           the desktop's tiles are: the reader's own words, or a word
           saying what it is; their picture, small, or a picture's glyph. -->
      <div class="row choose rule">
        <Icon name="divider" size={20} />
        <div class="text">
          <b id="dividers">Dividers</b>
          <span>How a divider looks on the page</span>
        </div>
        <div class="tiles" role="radiogroup" aria-labelledby="dividers">
          {#each DIVIDERS as d (d)}
            <button role="radio" class="tile" class:on={dividerWay === d} aria-checked={dividerWay === d} aria-label={DIVIDER_NAMES[d]} title={DIVIDER_NAMES[d]} onclick={() => chooseDivider(d)}>
              {#if d === 'text'}
                <span class="tile-words" class:none={!ownWords.trim()}>{ownWords.trim() || 'Text'}</span>
              {:else if d === 'picture'}
                {#if ownPicture}<img src={ownPicture.src} alt="" />{:else}<Icon name="picture" size={18} />{/if}
              {:else}
                {@const o = ornamentTile(d)}
                <span class="ornament" style:width="{o.w}px" style:height="{o.h}px">{@html o.svg}</span>
              {/if}
            </button>
          {/each}
        </div>
      </div>
      <!-- A divider of the reader's own: where its words are typed, or its
           picture picked again. -->
      {#if dividerWay === 'text'}
        <label class="row own">
          <span>Words</span>
          <input bind:this={wordsField} value={ownWords} oninput={typeWords} maxlength={TEXT_MOST} placeholder="~ ✦ ~" aria-label="A divider’s words" />
        </label>
        {#if !ownWords.trim()}
          <p class="row quiet own-said">Until there are words, dividers are {DIVIDER_NAMES[FALLBACK].toLowerCase()}.</p>
        {/if}
      {:else if dividerWay === 'picture'}
        <div class="row own">
          <span>Picture</span>
          <button class="pill" onclick={() => picker?.click()}>Choose…</button>
        </div>
      {/if}
      {#if pictureSaid}
        <p class="row said-here own-said" role="alert"><Icon name="warning" size={16} /> {pictureSaid}</p>
      {/if}
      <!-- Pictures of any kind the browser draws, an SVG drawing too. -->
      <input bind:this={picker} type="file" accept="image/*,.svg" hidden aria-hidden="true" onchange={pickPicture} />
    </section>

    <h2>This browser</h2>
    <section>
      {#if ios && !installed}
        <div class="row">
          <Icon name="warning" size={20} />
          <div class="text">
            <b>Keep your notes here offline</b>
            <span>Safari can clear what a site keeps. Use <b>Share → Add to Home Screen</b>, then pair Carnet there.</span>
          </div>
        </div>
      {/if}
      <div class="row" class:rule={ios && !installed}>
        <Icon name="trash" size={20} />
        <div class="text">
          <b>Forget this browser</b>
          <span>It leaves the account and forgets its copy of the notes. Your notes stay on your other devices.</span>
        </div>
        {#if !forgetting}
          <button class="pill" onclick={() => (forgetting = true)}>Forget</button>
        {/if}
      </div>
      {#if forgetting}
        <div class="confirm">
          <p>{waysBack({ recovery: !!sync.recovery, password: !!sync.password?.id, passkey: !!sync.passkeys?.length })}</p>
          <div class="buttons">
            <button class="pill" onclick={() => (forgetting = false)}>Cancel</button>
            <button class="pill danger" onclick={() => sync.forget()}>Yes, forget</button>
          </div>
        </div>
      {/if}
    </section>

    {#if !sync.invites?.owner && sync.features.includes('account-delete')}
      <h2>The account</h2>
      <section>
        <div class="row">
          <Icon name="trash" size={20} />
          <div class="text">
            <b>Delete the account</b>
            <span>Everything the server keeps of it, on every device.</span>
          </div>
          {#if !deletingAccount}
            <button class="pill" disabled={!online} onclick={() => (deletingAccount = true)}>Delete</button>
          {/if}
        </div>
        {#if deletingAccount}
          <div class="confirm">
            <p>Every note and file the server keeps goes, for good, and every device leaves the account. What’s on your computers stays there, in the notes folder.</p>
            <div class="buttons">
              <button class="pill" onclick={() => (deletingAccount = false)}>Cancel</button>
              <button class="pill danger" disabled={!online} onclick={from('account', () => sync.deleteAccount())}>Yes, delete the account</button>
            </div>
          </div>
        {/if}
        {@render said('account')}
      </section>
    {/if}

    {#if sync.error && errorAt === null}<p class="error" role="alert">{sync.error}</p>{/if}
    <p class="note">Account {sync.account}. Sync is end-to-end encrypted: the server keeps your notes sealed, and never sees a word of them. This browser keeps its keys sealed too.</p>
    <!-- Last of all, faint but legible: the welcome note again. -->
    <button class="faint" onclick={welcome}>Add the getting-started note</button>
  </div>
</article>

<style>
  article { height: 100%; overflow-y: auto; background: var(--page); }
  header { position: sticky; top: 0; display: flex; align-items: center; gap: 8px; min-height: 52px; padding: 8px 16px; padding-top: max(8px, env(safe-area-inset-top)); background: color-mix(in srgb, var(--page) 88%, transparent); backdrop-filter: blur(10px); z-index: 1; }
  h1 { font: 600 22px/1.2 var(--serif); margin: 0; }
  .back { display: inline-flex; padding: 6px; margin-left: -6px; border: 0; background: none; color: var(--ink); border-radius: var(--radius); cursor: pointer; }
  .body { max-width: 640px; margin: 0 auto; padding: 8px 16px calc(40px + env(safe-area-inset-bottom)); }
  h2 { font-size: 13px; font-weight: 600; color: var(--muted); margin: 18px 4px 8px; }
  section { background: var(--card); border-radius: var(--radius-card); box-shadow: 0 1px 3px #0000000d; overflow: hidden; }
  .row { display: flex; align-items: center; gap: 12px; padding: 12px 16px; margin: 0; color: var(--muted); }
  .row.rule { border-top: 1px solid var(--border); }
  .row.quiet, .row.ok { font-size: 14px; gap: 8px; }
  .row.danger { font-size: 14px; color: var(--danger); }
  .row.warn { font-size: 14px; gap: 8px; color: var(--warning); }
  .row.ok { color: var(--success); }
  .text { display: flex; flex-direction: column; gap: 2px; flex: 1; min-width: 0; }
  .text b { color: var(--ink); font-weight: 600; }
  .id { color: var(--faint); font-variant-numeric: tabular-nums; }
  .text span { font-size: 13.5px; }
  .pill { flex: none; padding: 7px 14px; border: 0; border-radius: 999px; background: var(--sunken); color: var(--ink); font-weight: 500; cursor: pointer; }
  .pill:disabled { opacity: 0.45; cursor: default; }
  .pill.primary { background: var(--primary); color: var(--on-accent); }
  .pill.danger { background: var(--danger); color: var(--card); }
  .confirm { padding: 0 16px 14px 48px; color: var(--muted); font-size: 13.5px; }
  .confirm p { margin: 0 0 10px; }
  .buttons { display: flex; gap: 8px; justify-content: flex-end; }
  .code { display: flex; align-items: center; gap: 20px; padding: 4px 16px 18px 48px; flex-wrap: wrap; }
  .qr { width: 168px; height: 168px; padding: 0; color: #1f1b18; background: #fff; border-radius: var(--radius); flex: none; }
  .qr :global(svg) { width: 100%; height: 100%; display: block; }
  .digits { font: 600 34px/1.1 var(--serif); color: var(--ink); margin: 0; letter-spacing: 0.02em; user-select: all; }
  .words { padding: 0 16px 16px 48px; }
  .invite { padding: 0 16px 16px 48px; }
  .naming input { flex: 1; min-width: 0; padding: 7px 12px; border: 0; border-radius: var(--radius); background: var(--sunken); color: var(--ink); font: inherit; font-size: 15px; outline: none; }
  .naming input:focus { box-shadow: 0 0 0 2px var(--accent-soft); }
  .naming.password { flex-wrap: wrap; }
  .naming.password input { flex: 1 1 180px; }
  .naming.password input[readonly] { color: var(--muted); }
  .naming.password .pw { flex: 1 1 180px; min-width: 0; display: flex; position: relative; }
  .naming.password .pw input { padding-right: 40px; }
  .eye {
    position: absolute; right: 4px; top: 50%; transform: translateY(-50%); display: inline-flex; padding: 5px; border: 0;
    border-radius: 6px; background: none; color: var(--muted); cursor: pointer;
  }
  .eye:hover { color: var(--ink); }
  .eye:focus-visible { outline: 2px solid var(--accent-ink); outline-offset: 0; }
  .invite p { margin: 0; font-size: 13px; color: var(--muted); }
  .invite .digits { margin-bottom: 8px; font-size: 26px; }
  .code-text { font-variant-numeric: tabular-nums; letter-spacing: 0.02em; }
  .words ol { list-style: none; margin: 0 0 10px; padding: 0; display: grid; grid-template-columns: repeat(auto-fill, minmax(120px, 1fr)); gap: 6px 12px; user-select: text; }
  .words li { font: 400 17px/1.4 var(--serif); color: var(--ink); display: flex; gap: 8px; align-items: baseline; }
  .words li span { width: 18px; text-align: right; font: 400 12px var(--sans); color: var(--muted); }
  .words p { margin: 0; font-size: 13px; color: var(--muted); }
  .error { color: var(--danger); font-size: 14px; margin: 14px 4px 0; }
  /* An error said by the part it came from, in the row's place. */
  .row.said-here { font-size: 14px; gap: 8px; color: var(--danger); }
  .note { color: var(--faint); font-size: 13px; margin: 18px 4px 0; }
  /* The desktop's: in the faintest grey that still reads, on a well
     under the pointer. */
  .faint { display: block; margin: 14px 0 0; padding: 6px 4px; border: 0; border-radius: var(--radius); background: none; color: var(--faint); font: inherit; font-size: 13px; cursor: pointer; }
  .faint:hover { background: var(--hover); }
  .row.choose { flex-wrap: wrap; }
  .segmented { display: inline-flex; flex: none; padding: 2px; border-radius: 999px; background: var(--sunken); }
  .segmented button { padding: 6px 12px; border: 0; border-radius: 999px; background: none; color: var(--muted); font: inherit; font-size: 14px; font-weight: 500; cursor: pointer; }
  .segmented button.on { background: var(--card); color: var(--ink); box-shadow: 0 1px 2px #0000001a; }
  .segmented button:focus-visible { outline: 2px solid var(--accent-ink); outline-offset: 0; }
  /* The dividers' tiles, under the row's words, as the desktop's: each
     72 × 40 on the page's colour, the chosen one ringed in the accent. */
  .tiles { display: flex; flex-wrap: wrap; gap: 6px; flex: 1 1 100%; padding-left: 32px; }
  .tile {
    display: inline-flex; align-items: center; justify-content: center; width: 72px; height: 40px; padding: 0 6px; box-sizing: border-box;
    border: 2px solid var(--border); border-radius: var(--radius); background: var(--page); color: var(--muted); cursor: pointer;
  }
  .tile:hover { border-color: var(--border-strong); }
  .tile.on { border-color: var(--accent-ink); color: var(--accent-ink); }
  .tile:focus-visible { outline: 2px solid var(--focus); outline-offset: 2px; }
  .tile .ornament { display: inline-flex; flex: none; }
  .tile .ornament :global(svg) { display: block; width: 100%; height: 100%; }
  .tile img { display: block; max-width: 60px; max-height: 26px; }
  .tile-words { max-width: 60px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 14px; }
  .tile-words.none { color: var(--faint); }
  .row.own { padding-top: 0; padding-left: 48px; font-size: 14px; }
  .row.own input { width: 200px; min-width: 0; padding: 7px 12px; border: 0; border-radius: var(--radius); background: var(--sunken); color: var(--ink); font: inherit; outline: none; }
  .row.own input:focus { box-shadow: 0 0 0 2px var(--accent-soft); }
  .row.own-said { padding-top: 0; padding-left: 48px; }
  @media (max-width: 480px) {
    .confirm, .code, .words, .invite { padding-left: 16px; }
    .tiles { padding-left: 0; }
    .row.own, .row.own-said { padding-left: 16px; }
  }
</style>
