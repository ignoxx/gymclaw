/* Service worker: reopening the app paints from this cache with no network wait, then the network
   refreshes it in the background (stale-while-revalidate). A deploy shows on the next open.
   Registered by app.js; served only by release builds, so debug builds keep reading web/ from disk.
   Data (/api/*), the calendar feed and the CSV export are never cached here: app.js keeps the last
   state in localStorage and polls for fresh data itself. */
const CACHE = 'gymclaw-shell-v4';

self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', event => event.waitUntil((async () => {
  for (const name of await caches.keys()) if (name !== CACHE) await caches.delete(name);
  await self.clients.claim();
})()));

/* Keep one copy per versioned file: a deploy's new `?v=` replaces the old one instead of piling up. */
async function store(cache, key, response) {
  const url = new URL(typeof key === 'string' ? key : key.url, location.href);
  if (url.searchParams.has('v')) {
    for (const old of await cache.keys()) {
      const oldUrl = new URL(old.url);
      if (oldUrl.pathname === url.pathname && oldUrl.href !== url.href) await cache.delete(old);
    }
  }
  await cache.put(key, response);
}

/* Stale-while-revalidate for HTML navigations: reopen paints immediately from cache with zero
   network wait, while fetching the latest shell in the background so deploys apply on the next open. */
async function navigate(event) {
  const cache = await caches.open(CACHE);
  const cached = await cache.match('/');
  const network = fetch(event.request, { cache: 'no-cache' }).then(async response => {
    if (response.ok) await store(cache, '/', response.clone());
    return response;
  });
  if (cached) {
    event.waitUntil(network.catch(() => {}));
    return cached;
  }
  return network;
}

/* Answer from the cache when it can; always refetch in the background unless the file is versioned
   (a `?v=` URL never changes). Falls back to the network when nothing is cached yet. */
async function respond(event, key) {
  const cache = await caches.open(CACHE);
  const cached = await cache.match(key);
  const url = new URL(event.request.url);
  const immutable = url.origin === location.origin && url.searchParams.has('v');
  if (cached && immutable) return cached;
  const network = fetch(event.request).then(async response => {
    if (response.ok) await store(cache, key, response.clone());
    return response;
  });
  if (!cached) return network;
  event.waitUntil(network.catch(() => {}));
  return cached;
}

self.addEventListener('fetch', event => {
  const request = event.request;
  if (request.method !== 'GET') return;
  const url = new URL(request.url);
  // Never intercept cross-origin scripts (e.g. telegram.org SDK): WKWebView fails opaque SW fetches.
  if (url.origin !== location.origin) return;
  // Every open of the app is `/` (Telegram's launch data rides in the #hash; `?swap=` is read by app.js).
  if (request.mode === 'navigate') {
    if (url.pathname === '/') event.respondWith(navigate(event));
    return;
  }
  const shell = url.searchParams.has('v') || url.pathname.startsWith('/illustrations/') || url.pathname.startsWith('/fonts/');
  if (shell) event.respondWith(respond(event, request));
});
