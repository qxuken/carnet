// The app's hash addresses keep browser Back working between notes and
// sections. A section is still URL-encoded as written in the Markdown.
export type Route =
  | { kind: 'list' }
  | { kind: 'note'; key: string; editing: boolean; fresh: boolean; section: string | null }
  | { kind: 'history'; key: string }
  | { kind: 'settings' };

export function readRoute(hash: string): Route {
  if (hash === '#settings') return { kind: 'settings' };
  const m = /^#note\/([0-9a-f]+)(?:\/(history|edit|new))?(?:\?section=(.*))?$/.exec(hash);
  if (m?.[2] === 'history') return { kind: 'history', key: m[1] };
  if (m) return { kind: 'note', key: m[1], editing: m[2] === 'edit' || m[2] === 'new', fresh: m[2] === 'new', section: m[3] === undefined ? null : new URLSearchParams(`section=${m[3]}`).get('section') };
  return { kind: 'list' };
}

export function noteAddress(key: string, href: string): string {
  const at = href.indexOf('#');
  const section = at >= 0 ? href.slice(at + 1) : '';
  return `#note/${key}${section ? `?section=${encodeURIComponent(section)}` : ''}`;
}

/// A new note recovered before its first save can have a different key.
/// Resume writing at the end of its words as for any existing note.
export function recoveredAddress(hash: string, recovered: ReadonlyMap<string, string>, exists: (key: string) => boolean): string {
  if (!recovered.size) return hash;
  const route = readRoute(hash);
  if (route.kind !== 'note' && route.kind !== 'history') return hash;
  const key = recovered.get(route.key);
  // A conflict copy must never take over the original's links or history.
  if (!key || key === route.key || exists(route.key)) return hash;
  if (route.kind === 'note' && route.fresh) return `#note/${key}/edit`;
  return hash.replace(`#note/${route.key}`, `#note/${key}`);
}
