(() => {
  'use strict';
  const appId = __DEMO_ID_JSON__;
  const shim = __SHIM_JSON__;
  const broker = `${__API_BASE_JSON__}/demos/${encodeURIComponent(appId)}`;
  const base = 'https://saturn-preview.invalid/';
  const status = document.getElementById('status');
  const active = new Map();
  const headersAllowed = /^(accept|content-type|range|if-none-match|if-modified-since|last-event-id|x-(?!saturn-|forwarded-)[a-z0-9-]+)$/;
  function appPath(raw, relative = '/') {
    if (typeof raw !== 'string' || raw.length > 8192 || raw.includes('\\')) throw Error('App-relative URL required');
    const url = new URL(raw, new URL(relative, base));
    if (url.origin !== new URL(base).origin || url.username || url.password) throw Error('External URLs are unsupported');
    return url.pathname + url.search;
  }
  function toBase64(bytes) {
    let string = '';
    for (let start = 0; start < bytes.length; start += 8192) string += String.fromCharCode(...bytes.subarray(start, start + 8192));
    return btoa(string);
  }
  function cleanHeaders(entries) {
    if (!Array.isArray(entries) || entries.length > 32) throw Error('Invalid app headers');
    const result = {};
    for (const pair of entries) {
      if (!Array.isArray(pair) || pair.length !== 2 || typeof pair[0] !== 'string' || typeof pair[1] !== 'string') throw Error('Invalid app header');
      const name = pair[0].toLowerCase();
      if (pair[1].length > 8192) throw Error('Invalid app header');
      if (headersAllowed.test(name)) result[name] = pair[1];
    }
    return result;
  }
  async function appFetch(path, method = 'GET', headers = [], bytes = new Uint8Array(), signal) {
    if (!(bytes instanceof Uint8Array) || bytes.byteLength > 512 * 1024 || !/^(GET|HEAD|POST|PUT|PATCH|DELETE|OPTIONS)$/.test(method)) throw Error('Invalid app request');
    // This is the only HTTP destination. Frame messages never provide a broker id, host, credentials or management path.
    return fetch(broker + '/http', {method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
      headers: {'content-type': 'application/json'},
      body: JSON.stringify({method, path: appPath(path), headers: cleanHeaders(headers), body_base64: toBase64(bytes)})});
  }
  let resourceBytes = 0;
  const resources = new Map();
  function blob(bytes, type) {
    // Opaque frames cannot read a trusted-origin blob under modern storage partitioning.
    // Data assets carry only app bytes and execute exclusively inside the sandbox.
    const mime = /^[-a-z0-9.+]+\/[-a-z0-9.+]+$/i.test(type) ? type : 'application/octet-stream';
    const data = typeof bytes === 'string' ? new TextEncoder().encode(bytes) : bytes;
    return `data:${mime};base64,${toBase64(data)}`;
  }
  async function resource(raw, relative, kind, depth = 0) {
    if (depth > 8 || resources.size > 128) throw Error('Too many preview assets');
    if (kind === 'image' && /^data:image\//i.test(raw)) return raw;
    const path = appPath(raw, relative);
    const key = kind + ':' + path;
    if (resources.has(key)) return resources.get(key);
    const promise = (async () => {
      const response = await appFetch(path);
      if (!response.ok) throw Error('App asset unavailable');
      const bytes = new Uint8Array(await response.arrayBuffer());
      resourceBytes += bytes.byteLength;
      if (bytes.byteLength > 8 * 1024 * 1024 || resourceBytes > 32 * 1024 * 1024) throw Error('Preview assets exceed limit');
      if (kind === 'css') return blob(await css(new TextDecoder().decode(bytes), path, depth + 1), 'text/css');
      return blob(bytes, kind === 'script' ? 'text/javascript' : response.headers.get('content-type')?.split(';')[0].trim() || 'application/octet-stream');
    })();
    resources.set(key, promise);
    return promise;
  }
  async function css(text, path, depth) {
    // Conservative parser: complex CSS imports/base paths are outside the supported contract.
    text = text.replace(/@import\s+(?:url\([^)]*\)|["'][^"']*["'])[^;]*;/gi, '');
    const urls = [...text.matchAll(/url\(\s*(["']?)([^"')]+)\1\s*\)/gi)];
    for (const match of urls.reverse()) {
      let url = '';
      try { url = await resource(match[2].trim(), path, 'image', depth); } catch (_) { /* Unsupported destinations become inert. */ }
      text = text.slice(0, match.index) + `url("${url}")` + text.slice(match.index + match[0].length);
    }
    return text;
  }
  async function buildFrame() {
    const response = await appFetch('/');
    if (!response.ok) throw Error('App preview unavailable');
    const html = await response.text();
    if (html.length > 8 * 1024 * 1024) throw Error('App document exceeds limit');
    // Template parsing is inert: app scripts, images and frames never enter the trusted parent DOM.
    const template = document.createElement('template');
    template.innerHTML = html;
    const documentRoot = template.content;
    documentRoot.querySelectorAll('base,meta[http-equiv],iframe,frame,object,embed').forEach(node => node.remove());
    for (const node of documentRoot.querySelectorAll('script[src],link[href],img[src],source[src],video[src],audio[src],video[poster]')) {
      const tag = node.tagName.toLowerCase();
      const attr = node.hasAttribute('poster') ? 'poster' : tag === 'link' ? 'href' : 'src';
      if (tag === 'link' && node.rel.toLowerCase() !== 'stylesheet') { node.remove(); continue; }
      try {
        node.setAttribute(attr, await resource(node.getAttribute(attr), '/', tag === 'script' ? 'script' : tag === 'link' ? 'css' : 'image'));
        node.removeAttribute('integrity'); node.removeAttribute('crossorigin');
      } catch (_) { node.removeAttribute(attr); }
    }
    documentRoot.querySelectorAll('[srcset]').forEach(node => node.removeAttribute('srcset'));
    for (const node of documentRoot.querySelectorAll('style')) node.textContent = await css(node.textContent, '/', 0);
    for (const node of documentRoot.querySelectorAll('[style]')) node.setAttribute('style', await css(node.getAttribute('style'), '/', 0));
    documentRoot.querySelectorAll('a[href],area[href]').forEach(node => {
      const href = node.getAttribute('href');
      const target = node.getAttribute('target')?.toLowerCase();
      if (node instanceof HTMLAnchorElement && href.startsWith('#') && (!target || target === '_self') &&
          !['download', 'ping', 'attributionsrc'].some(attr => node.hasAttribute(attr))) {
        // Bare hashes resolve against the viewer URL, not the srcdoc URL.
        node.setAttribute('href', 'about:srcdoc' + href);
        node.setAttribute('target', '_self');
      } else {
        node.removeAttribute('href');
        node.title = 'Only same-document fragment links are supported in isolated previews';
      }
    });
    const policy = "default-src 'none'; script-src 'unsafe-inline' blob: data:; style-src 'unsafe-inline' blob: data:; img-src blob: data:; media-src blob: data:; font-src blob: data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'";
    const script = shim.replaceAll('</script', '<\\/script');
    const frame = document.createElement('iframe');
    frame.sandbox = 'allow-scripts'; frame.referrerPolicy = 'no-referrer'; frame.title = 'Opaque isolated app';
    const channel = new MessageChannel();
    const port = channel.port1;
    port.onmessage = event => handle(port, event.data);
    frame.addEventListener('load', () => {
      frame.contentWindow.postMessage({type: 'saturn-app-init'}, '*', [channel.port2]);
      status.textContent = 'HTTP / SSE / WebSocket · no cookies or storage';
    }, {once: true});
    frame.srcdoc = `<!doctype html><meta http-equiv="Content-Security-Policy" content="${policy}"><script>${script}<\/script>` + template.innerHTML;
    document.body.append(frame);
  }
  async function handle(port, message) {
    if (!message || !Number.isSafeInteger(message.id) || message.id < 1 || message.id > 1e9) return;
    const id = message.id;
    const send = (type, data = {}, transfer = []) => port.postMessage({id, type, ...data}, transfer);
    try {
      if (message.type === 'cancel') { const operation = active.get(id); if (operation instanceof WebSocket) operation.close(); else operation?.abort(); active.delete(id); return; }
      if (message.type === 'ws-send') { const socket = active.get(id); if (socket instanceof WebSocket && (typeof message.data === 'string' || message.data instanceof ArrayBuffer) && (typeof message.data === 'string' ? message.data.length : message.data.byteLength) <= 512 * 1024) socket.send(message.data); return; }
      if (message.type === 'ws-close') { const socket = active.get(id); if (socket instanceof WebSocket) socket.close(); active.delete(id); return; }
      if (active.has(id) || active.size >= 32) throw Error('Preview request limit exceeded');
      if (message.type === 'http') {
        const controller = new AbortController(); active.set(id, controller);
        const response = await appFetch(message.path, message.method, message.headers, new Uint8Array(message.body || new ArrayBuffer(0)), controller.signal);
        send('response', {status: response.status, headers: [...response.headers].filter(([name]) => /^(content-type|content-encoding|etag|last-modified|content-range|accept-ranges)$/.test(name))});
        if (response.body) {
          const reader = response.body.getReader();
          while (true) {
            const {value, done} = await reader.read(); if (done) break;
            send('chunk', {bytes: value.buffer}, [value.buffer]);
          }
        }
        send('end'); active.delete(id);
      } else if (message.type === 'ws') {
        const path = appPath(message.path);
        const endpoint = new URL(broker + '/ws', location.href);
        endpoint.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
        endpoint.searchParams.set('path', path);
        const socket = new WebSocket(endpoint); socket.binaryType = 'arraybuffer'; active.set(id, socket);
        socket.onopen = () => send('ws-open');
        socket.onmessage = event => { const data = event.data; send('ws-data', {data}, data instanceof ArrayBuffer ? [data] : []); };
        socket.onerror = () => send('error', {error: 'App WebSocket unavailable'});
        socket.onclose = () => { send('ws-close'); active.delete(id); };
      } else throw Error('Unsupported app operation');
    } catch (_) { active.delete(id); send('error', {error: 'Isolated preview request failed'}); }
  }
  window.addEventListener('pagehide', () => { for (const operation of active.values()) { if (operation instanceof WebSocket) operation.close(); else operation.abort(); }  });
  buildFrame().catch(() => { status.textContent = 'Preview unavailable: app must use supported relative assets and transport'; });
})();
