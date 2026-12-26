(async () => {
  const output = document.createElement('pre'); output.id = 'results'; document.body.append(output);
  const results = {};
  const render = () => { output.textContent = JSON.stringify(results); };
  try {
    results.http = await (await fetch('/echo', {method: 'POST', headers: {'content-type': 'text/plain', 'authorization': 'must-not-forward', 'cookie': 'must-not-forward', 'x-saturn-tailnet-proof': 'must-not-forward'}, body: 'browser-http'})).json();
    render();
    const source = new EventSource('/sse');
    source.addEventListener('hello', event => { results.sse = {data: event.data, id: event.lastEventId}; source.close(); render(); });
    const socket = new WebSocket('/ws');
    socket.onopen = () => socket.send('browser-ws');
    socket.onmessage = event => { results.ws = event.data; socket.close(); render(); };
    try { results.cookie = document.cookie; } catch (_) { results.cookie = 'opaque-blocked'; }
    try { localStorage.setItem('probe', 'unsafe'); results.storage = 'unsafe'; } catch (_) { results.storage = 'opaque-blocked'; }
    try { results.parent = parent.document.cookie; } catch (_) { results.parent = 'opaque-blocked'; }
    render();
  } catch (error) { results.error = String(error); render(); }
})();
