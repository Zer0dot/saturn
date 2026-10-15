(() => {
  'use strict';
  const base = 'https://saturn-preview.invalid/';
  let channel, sequence = 0;
  const pending = new Map();
  let readyResolve;
  const ready = new Promise(resolve => { readyResolve = resolve; });
  function init(event) {
    if (event.source !== parent || event.data?.type !== 'saturn-app-init' || event.ports.length !== 1 || channel) return;
    channel = event.ports[0]; channel.onmessage = receive; channel.start();
    window.removeEventListener('message', init); readyResolve();
  }
  window.addEventListener('message', init);
  function path(raw) {
    if (typeof raw !== 'string' || raw.includes('\\') || raw.length > 8192) throw new TypeError('Only app-relative URLs are supported');
    const url = new URL(raw, base);
    if (url.origin !== new URL(base).origin || url.username || url.password) throw new TypeError('External URLs are unsupported');
    return url.pathname + url.search;
  }
  async function send(message, transfer = []) { await ready; channel.postMessage(message, transfer); }
  function next() { if (++sequence > 1e9) throw Error('Preview request limit'); return sequence; }
  function receive(event) {
    const message = event.data;
    const operation = pending.get(message?.id); if (!operation) return;
    operation(message);
  }
  window.fetch = async function(input, options = {}) {
    const isRequest = input instanceof Request;
    const appPath = path(isRequest ? input.url : input instanceof URL ? input.href : String(input));
    const method = (options.method || (isRequest ? input.method : 'GET')).toUpperCase();
    const headers = new Headers(options.headers || (isRequest ? input.headers : undefined));
    const signal = options.signal || (isRequest ? input.signal : undefined);
    if (signal?.aborted) throw new DOMException('Aborted', 'AbortError');
    let body = new ArrayBuffer(0);
    if (options.body != null) body = await new Response(options.body).arrayBuffer();
    else if (isRequest && input.body) body = await input.clone().arrayBuffer();
    if (body.byteLength > 512 * 1024) throw new TypeError('App request body too large');
    const id = next();
    let streamController;
    let received = false;
    const stream = new ReadableStream({start(controller) { streamController = controller; }, cancel() { send({id, type: 'cancel'}); pending.delete(id); }});
    return new Promise((resolve, reject) => {
      const aborted = () => { send({id, type: 'cancel'}); pending.delete(id); const error = new DOMException('Aborted', 'AbortError'); if (received) streamController.error(error); else reject(error); };
      signal?.addEventListener('abort', aborted, {once: true});
      const finish = () => { pending.delete(id); signal?.removeEventListener('abort', aborted); };
      pending.set(id, message => {
        if (message.type === 'response') {
          received = true;
          resolve(new Response([101, 204, 205, 304].includes(message.status) || method === 'HEAD' ? null : stream, {status: message.status, headers: message.headers}));
        } else if (message.type === 'chunk') streamController.enqueue(new Uint8Array(message.bytes));
        else if (message.type === 'end') { streamController.close(); finish(); }
        else if (message.type === 'error') { const error = new TypeError(message.error); if (received) streamController.error(error); else reject(error); finish(); }
      });
      send({id, type: 'http', method, path: appPath, headers: [...headers], body}, [body]).catch(reject);
    });
  };
  class PreviewEventSource extends EventTarget {
    static CONNECTING = 0; static OPEN = 1; static CLOSED = 2;
    CONNECTING = 0; OPEN = 1; CLOSED = 2;
    constructor(url) {
      super(); this.url = String(url); this.withCredentials = false; this.readyState = 0;
      this.controller = new AbortController(); this.lastId = ''; this.running = true;
      const appPath = path(String(url));
      this.run(appPath);
    }
    emit(name, event) { this.dispatchEvent(event); this['on' + name]?.call(this, event); }
    async run(appPath) {
      while (this.running) {
        try {
          const headers = {'accept': 'text/event-stream'};
          if (this.lastId) headers['last-event-id'] = this.lastId;
          const response = await window.fetch(appPath, {headers, signal: this.controller.signal});
          if (!response.ok || !response.headers.get('content-type')?.startsWith('text/event-stream')) throw Error('SSE unavailable');
          this.readyState = 1; this.emit('open', new Event('open'));
          const reader = response.body.getReader(); const decoder = new TextDecoder();
          let buffer = '', data = [], eventName = 'message';
          const line = value => {
            if (!value) { if (data.length) this.emit(eventName, new MessageEvent(eventName, {data: data.join('\n'), lastEventId: this.lastId})); data = []; eventName = 'message'; return; }
            if (value.startsWith(':')) return;
            const colon = value.indexOf(':'); const key = colon < 0 ? value : value.slice(0, colon);
            let text = colon < 0 ? '' : value.slice(colon + 1); if (text.startsWith(' ')) text = text.slice(1);
            if (key === 'data') data.push(text); else if (key === 'event') eventName = text; else if (key === 'id' && !text.includes('\0')) this.lastId = text;
          };
          while (this.running) {
            const {value, done} = await reader.read(); if (done) break;
            buffer += decoder.decode(value, {stream: true});
            if (buffer.length > 1024 * 1024) throw Error('SSE event too large');
            let end;
            while ((end = buffer.indexOf('\n')) >= 0) { line(buffer.slice(0, end).replace(/\r$/, '')); buffer = buffer.slice(end + 1); }
          }
        } catch (_) { if (this.running) this.emit('error', new Event('error')); }
        if (this.running) { this.readyState = 0; await new Promise(resolve => setTimeout(resolve, 1000)); }
      }
    }
    close() { this.running = false; this.readyState = 2; this.controller.abort(); }
  }
  class PreviewWebSocket extends EventTarget {
    static CONNECTING = 0; static OPEN = 1; static CLOSING = 2; static CLOSED = 3;
    CONNECTING = 0; OPEN = 1; CLOSING = 2; CLOSED = 3;
    constructor(url, protocols) {
      super();
      if (protocols && (typeof protocols === 'string' || protocols.length)) throw new TypeError('WebSocket subprotocols are unsupported');
      this.url = String(url); this.protocol = ''; this.extensions = ''; this.binaryType = 'blob'; this.bufferedAmount = 0; this.readyState = 0;
      this.id = next();
      const appPath = path(String(url));
      pending.set(this.id, message => {
        if (message.type === 'ws-open') { this.readyState = 1; this.emit('open', new Event('open')); }
        else if (message.type === 'ws-data') this.emit('message', new MessageEvent('message', {data: message.data instanceof ArrayBuffer && this.binaryType === 'blob' ? new Blob([message.data]) : message.data}));
        else if (message.type === 'error') this.emit('error', new Event('error'));
        else if (message.type === 'ws-close') { this.readyState = 3; pending.delete(this.id); this.emit('close', new CloseEvent('close', {code: 1000, wasClean: true})); }
      });
      send({id: this.id, type: 'ws', path: appPath});
    }
    emit(name, event) { this.dispatchEvent(event); this['on' + name]?.call(this, event); }
    send(data) {
      if (this.readyState !== 1) throw new DOMException('WebSocket is not open', 'InvalidStateError');
      if (typeof data === 'string') { if (data.length > 512 * 1024) throw Error('Message too large'); send({id: this.id, type: 'ws-send', data}); }
      else if (data instanceof Blob) data.arrayBuffer().then(bytes => this.send(bytes));
      else { const bytes = data instanceof ArrayBuffer ? data.slice(0) : ArrayBuffer.isView(data) ? data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength) : null; if (!bytes || bytes.byteLength > 512 * 1024) throw new TypeError('Invalid WebSocket message'); send({id: this.id, type: 'ws-send', data: bytes}, [bytes]); }
    }
    close() { if (this.readyState >= 2) return; this.readyState = 2; send({id: this.id, type: 'ws-close'}); }
  }
  window.EventSource = PreviewEventSource;
  window.WebSocket = PreviewWebSocket;
})();
