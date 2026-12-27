import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { VitePWA } from 'vite-plugin-pwa';

// The viewer is a static app (docs/SYNC.md §8): carnet-server serves the
// build at `/`, and its socket at /v1/sync. In development, Vite proxies
// the socket to a server running beside it (CARNET_SERVER, or :8787).
const server = process.env.CARNET_SERVER ?? 'http://127.0.0.1:8787';

export default defineConfig({
  plugins: [
    svelte(),
    VitePWA({
      registerType: 'autoUpdate',
      injectRegister: 'auto',
      includeAssets: ['icon.svg', 'icon-256.png', 'fonts/*.woff2'],
      manifest: {
        name: 'Carnet',
        short_name: 'Carnet',
        description: 'Your Carnet notes, in a browser.',
        start_url: '/',
        display: 'standalone',
        background_color: '#fcfaf7',
        theme_color: '#fcfaf7',
        icons: [
          { src: 'icon-256.png', sizes: '256x256', type: 'image/png' },
          { src: 'icon.svg', sizes: 'any', type: 'image/svg+xml' },
        ],
      },
      workbox: {
        globPatterns: ['**/*.{js,css,html,wasm,woff2,svg,png}'],
        maximumFileSizeToCacheInBytes: 8 * 1024 * 1024,
        // An unchanged index.html can have a new connect-src after a
        // bucket migration. Fetch the current policy on navigation. A
        // separate precache URL keeps the first offline reload working
        // without allowing the precache route to intercept live visits.
        navigateFallback: null,
        manifestTransforms: [async (manifest) => ({
          manifest: manifest.map(entry => entry.url === 'index.html'
            ? { ...entry, url: 'index.html?offline' } : entry),
        })],
        runtimeCaching: [{
          urlPattern: ({ url, request, sameOrigin }) => sameOrigin && request.mode === 'navigate'
            && (url.pathname === '/' || url.pathname === '/index.html'),
          // Only the active worker's precache has matching JS and wasm.
          // A host can also serve a landing page at / instead of Carnet.
          handler: 'NetworkOnly',
          options: {
            plugins: [{
              // Bound the wait on a stalled gateway. Workbox's generator
              // only accepts networkTimeoutSeconds with NetworkFirst.
              requestWillFetch: async ({ request }) =>
                new Request(request, { signal: AbortSignal.timeout(2000) }),
              // A gateway outage still needs to open the offline editor.
              fetchDidSucceed: async ({ response }) => {
                if (response.status >= 500) throw new Error('Server unavailable');
                return response;
              },
            }],
            precacheFallback: { fallbackURL: 'index.html?offline' },
          },
        }],
      },
    }),
  ],
  server: {
    proxy: { '/v1': { target: server, ws: true } },
  },
  build: { target: 'es2022' },
});
