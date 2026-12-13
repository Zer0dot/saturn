'use strict';
// Run via the Rust test with NODE_PATH providing playwright-core.
const assert = require('node:assert/strict');
const {chromium} = require('playwright-core');
const srcdoc = require('node:fs').readFileSync(0, 'utf8');

async function pairedScene(browser) {
  const page = await browser.newPage();
  const requests = [];
  await page.route('https://scene.invalid/**', route => {
    requests.push(route.request().url());
    return route.abort();
  });
  await page.route('https://scene.invalid/', route => route.fulfill({contentType:'text/html', body:'<body>'}));
  await page.goto('https://scene.invalid/');
  await page.evaluate(srcdoc => {
    const channel = new MessageChannel();
    window.messages = [];
    const frames = ['left', 'right'].map(side => {
      const frame = document.createElement('iframe');
      frame.sandbox = 'allow-scripts';
      frame.name = side;
      frame.srcdoc = srcdoc;
      document.body.append(frame);
      return frame;
    });
    const source = `
      const [left,right] = scene.views;
      scene.ui({tag:'button', id:'approve', text:'<Start>', pressed:false,
        style:{background:'url(https://scene.invalid/style)'}}, right.side);
      scene.input = e => {
        if (e.side === 'right' && e.id === 'approve') {
          scene.controls([{type:'button', id:'fail', label:'Started'}], left.side);
          scene.propose('Start', 'Started');
        }
        if (e.id === 'fail') throw Error('Broken\\nscene');
      };
      fetch('https://scene.invalid/fetch').catch(() => {
        left.ctx.fillRect(0,0,1,1);
        scene.save({value:scene.state + 1, document:typeof document,
          alpha:left.ctx.getImageData(0,0,1,1).data[3]});
      });`;
    onmessage = event => {
      const frame = frames.find(f => event.source === f.contentWindow);
      if (!frame || event.origin !== 'null') return;
      const message = JSON.parse(event.data);
      if (message.type !== 'ready') return messages.push(message);
      frame.contentWindow.postMessage(JSON.stringify({type:'init', source,
        placement:frame.name, state:41}), '*', [frame === frames[0] ? channel.port1 : channel.port2]);
    };
  }, srcdoc);
  await page.waitForFunction(() => messages.length);
  assert.deepEqual(await page.evaluate(() => messages[0]),
    {type:'state', state:{value:42, document:'undefined', alpha:255}});
  await page.frameLocator('[name=right]').getByRole('button', {name:'<Start>', pressed:false}).click();
  await page.frameLocator('[name=left]').getByText('Started').waitFor();
  await page.waitForFunction(() => messages.length === 2);
  assert.deepEqual(await page.evaluate(() => messages[1]),
    {type:'proposal', label:'Start', result:'Started'});
  await page.frameLocator('[name=left]').getByText('Started').click();
  await page.waitForFunction(() => messages.length === 3);
  const error = await page.evaluate(() => messages[2]);
  assert.equal(error.type, 'error');
  assert.match(error.message, /Broken scene/);
  assert.deepEqual(requests, []);
}

(async () => {
  const browser = await chromium.launch({executablePath:process.env.CHROMIUM});
  try { await pairedScene(browser); await resourceScene(browser); }
  finally { await browser.close(); }
})();

async function resourceScene(browser) {
  const page = await browser.newPage();
  await page.route('https://scene.invalid/', route => route.fulfill({contentType:'text/html', body:'<body>'}));
  await page.goto('https://scene.invalid/');
  await page.evaluate(srcdoc => {
    window.results = [];
    window.reads = [];
    const canvas = document.createElement('canvas');
    canvas.width = 9;
    canvas.getContext('2d').fillRect(0,0,9,9);
    const png = Uint8Array.from(atob(canvas.toDataURL().split(',')[1]), c => c.charCodeAt(0));
    const source = `
      Promise.all([scene.text(0), scene.image(1), scene.tile(2,3,1,4),
        scene.text(3).catch(() => 'denied')]).then(([text,image,tile,error]) => {
          const {ctx} = scene.views[0];
          ctx.drawImage(tile,0,0);
          scene.save([scene.views.map(v => v.side),text,image.width,tile.width,error,
            ctx.getImageData(0,0,1,1).data[3]]);
        });`;
    onmessage = event => {
      const message = JSON.parse(event.data);
      if (message.type === 'ready') {
        event.source.postMessage(JSON.stringify({type:'init',source,placement:'right'}), '*');
      } else if (event.ports.length) {
        reads.push(message);
        const data = message.index === 0 ? ['text/plain',new TextEncoder().encode('café').buffer] :
          message.index === 3 ? null : ['image/png',png.buffer];
        event.ports[0].postMessage(data);
      } else results.push(message);
    };
    const frame = document.createElement('iframe');
    frame.sandbox = 'allow-scripts';
    frame.srcdoc = srcdoc;
    document.body.append(frame);
  }, srcdoc);
  await page.waitForFunction(() => results.length);
  assert.deepEqual(await page.evaluate(() => reads), [
    {kind:'text',index:0}, {kind:'image',index:1}, {kind:'tile',index:2,z:3,x:1,y:4}, {kind:'text',index:3}
  ]);
  assert.deepEqual(await page.evaluate(() => results),
    [{type:'state',state:[['right'],'café',9,9,'denied',255]}]);
}
