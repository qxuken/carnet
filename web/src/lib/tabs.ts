// A vault is one encrypted record. Serialize opening, replaying drafts
// and replacing it across pages, including offline service-worker starts.
// The lock manager releases a page's locks even on a renderer crash.
export class Tabs {
  readonly id = crypto.randomUUID();
  private channel?: BroadcastChannel;

  async start(refresh: () => void) {
    if (!navigator.locks) return;
    // A duplicated tab inherits sessionStorage. Its new document must
    // own a different draft namespace for as long as it can still type.
    await new Promise<void>((resolve, reject) => {
      void navigator.locks.request('carnet-drafts-' + this.id, () => {
        resolve();
        return new Promise<void>(() => {});
      }).catch(reject);
    });
    if (typeof BroadcastChannel !== 'undefined') {
      this.channel = new BroadcastChannel('carnet-saves');
      this.channel.onmessage = refresh;
    }
  }

  changed() {
    this.channel?.postMessage(null);
  }

  async exclusive<T>(work: () => Promise<T>): Promise<T> {
    return navigator.locks ? await navigator.locks.request('carnet-vault', work) : work();
  }

  /// Only one setup page may consume a code before its identity is saved.
  async setup(work: () => Promise<void>) {
    if (!navigator.locks) return work();
    await navigator.locks.request('carnet-setup', { ifAvailable: true }, (lock) => {
      if (!lock) throw new Error('Finish connecting in the other Carnet tab first.');
      return work();
    });
  }

  async abandoned(owner: string) {
    if (!owner || !navigator.locks) return true;
    return navigator.locks.request('carnet-drafts-' + owner, { ifAvailable: true }, (lock) => !!lock);
  }
}
