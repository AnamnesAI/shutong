// 壳缓存——网络优先，离线回退壳页；API 永不缓存
// F-：缓存键剥离 query——带 ?key= 的 URL 原样 c.put 会把密钥持久化进 Cache Storage。
// 旧版本（v1）里已残留的带参缓存条目由缓存名 +1 触发 activate 按名整删。
const SHELL = 'shutong-ui-v2';
const SHELL_ASSETS = ['/ui/', '/ui/favicon.svg'];
// 缓存键=URL 去 query；new Request 保证与 put/match 的 RequestInfo 形态一致
function cacheKey(request) {
  const u = new URL(request.url);
  u.search = '';
  return new Request(u.toString());
}
self.addEventListener('install', e => {
  e.waitUntil(caches.open(SHELL).then(c => c.addAll(SHELL_ASSETS)).then(() => self.skipWaiting()));
});
self.addEventListener('activate', e => {
  e.waitUntil(caches.keys().then(keys =>
    Promise.all(keys.filter(k => k !== SHELL).map(k => caches.delete(k))))
    .then(() => self.clients.claim()));
});
self.addEventListener('fetch', e => {
  const url = new URL(e.request.url);
  if (e.request.method !== 'GET' || url.pathname.startsWith('/api/')) return;
  if (!url.pathname.startsWith('/ui/')) return;
  const key = cacheKey(e.request);
  e.respondWith(
    fetch(e.request).then(r => {
      const copy = r.clone();
      caches.open(SHELL).then(c => c.put(key, copy));
      return r;
    }).catch(() => caches.match(key).then(m => m || caches.match('/ui/')))
  );
});
