'use strict';
// Run via the Rust test with NODE_PATH providing playwright-core.
const assert = require('node:assert/strict');
const {chromium} = require('playwright-core');
const srcdoc = require('node:fs').readFileSync(0, 'utf8');

async function pairedScene(browser) {
  const page = await browser.newPage();
  const requests = [];
  await page.addInitScript(() => {
    window.ticks = 0;
    const send = Worker.prototype.postMessage;
    Worker.prototype.postMessage = function(data, ...rest) {
      if (data.type === 'tick') ticks++;
      return send.call(this, data, ...rest);
    };
  });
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
          let frames = 0;
          scene.frame = () => {
            if (++frames < 3) return;
            scene.frame = null;
            scene.controls([{type:'button', id:'fail', label:'Started'}], left.side);
            scene.propose('Start', 'Started');
          };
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
  assert.equal(await page.frameLocator('[name=left]').locator('canvas').evaluate(el =>
    el.dispatchEvent(new WheelEvent('wheel', {ctrlKey:true,deltaY:100,cancelable:true}))), true);
  const staticTicks = () => page.frame({name:'left'}).evaluate(async () => {
    const start = ticks;
    for (let i = 0; i < 8; i++) await new Promise(requestAnimationFrame);
    return ticks - start;
  });
  assert.ok(await staticTicks() <= 1, 'static worker only receives a watchdog heartbeat');
  await page.frameLocator('[name=right]').getByRole('button', {name:'<Start>', pressed:false}).click();
  await page.frameLocator('[name=left]').getByText('Started').waitFor();
  await page.waitForFunction(() => messages.length === 2);
  assert.deepEqual(await page.evaluate(() => messages[1]),
    {type:'proposal', label:'Start', result:'Started'});
  assert.ok(await staticTicks() <= 1, 'removing the frame callback returns to idle');
  await page.frameLocator('[name=right]').getByRole('button').press('Escape');
  await page.waitForFunction(() => messages.length === 3);
  assert.deepEqual(await page.evaluate(() => messages[2]), {type:'escape'});
  await page.frameLocator('[name=left]').getByText('Started').click();
  await page.waitForFunction(() => messages.length === 4);
  const error = await page.evaluate(() => messages[3]);
  assert.equal(error.type, 'error');
  assert.match(error.message, /Broken scene/);
  assert.deepEqual(requests, []);
}

(async () => {
  const browser = await chromium.launch({executablePath:process.env.CHROMIUM});
  try { await pairedScene(browser); await resourceScene(browser); await mapScene(browser); }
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

async function mapScene(browser) {
  const page = await browser.newPage({hasTouch:true});
  const source = require('node:fs').readFileSync('../../docs/examples/scenes/gramercy.js', 'utf8');
  await page.route('https://scene.invalid/', route => route.fulfill({contentType:'text/html',
    body:'<!doctype html><iframe style="border:0" sandbox="allow-scripts" width="600" height="480"></iframe>'}));
  await page.goto('https://scene.invalid/');
  await page.evaluate(({source,srcdoc}) => {
    window.saved = null;
    window.tiles = [];
    window.captures = 0;
    onmessage = event => {
      if (event.data instanceof ImageBitmap) {
        const image = event.data;
        if (!image.width || !image.height || image.width > 1024 || image.height > 1024)
          throw Error('Invalid scene preview dimensions');
        const surface = new OffscreenCanvas(image.width, image.height);
        const ctx = surface.getContext('2d');
        ctx.drawImage(image, 0, 0);
        image.close();
        if (ctx.getImageData(0, 0, 1, 1).data[3]) captures++;
        return;
      }
      const msg = JSON.parse(event.data);
      if (msg.type === 'ready') event.source.postMessage(JSON.stringify({type:'init',source,placement:'inline',preview:true}), '*');
      else if (msg.type === 'state') window.saved = msg.state;
      else if (event.ports.length) {
        tiles.push(msg);
        event.ports[0].postMessage(null);
      } else throw Error(msg.message);
    };
    document.querySelector('iframe').srcdoc = srcdoc;
  }, {source,srcdoc});
  const frame = page.frameLocator('iframe');
  const canvas = frame.locator('canvas');
  await frame.getByRole('button', {name:'Zoom in'}).waitFor();
  const wheel = () => canvas.evaluate(el => el.dispatchEvent(new WheelEvent('wheel', {deltaY:100,cancelable:true})));
  assert.equal(await wheel(), true);
  const {x,y,width,height} = await canvas.boundingBox();
  const px = x + width/2 + 80, py = y + Math.floor(height/2);
  await page.mouse.click(px,py);
  await page.waitForFunction(() => saved?.zoom === 16);
  const initial = await page.evaluate(() => saved);
  await page.mouse.wheel(0,-80);
  await page.waitForFunction(() => saved?.zoom === 16.5);
  const anchor = state => state.x + 80/(256*2**state.zoom);
  assert.ok(Math.abs(anchor(initial)-anchor(await page.evaluate(() => saved))) < 1e-10);
  await page.mouse.dblclick(px,py);
  await page.waitForFunction(() => saved?.zoom === 17.5);
  await page.keyboard.press('Escape');
  assert.equal(await wheel(), true);
  await frame.getByRole('button', {name:'Zoom out'}).click();
  await page.waitForFunction(() => saved?.zoom === 16.5);
  await frame.getByRole('button', {name:'Zoom in'}).click();
  await page.waitForFunction(() => saved?.zoom === 17.5);
  await frame.getByRole('button', {name:'Recenter'}).click();
  await page.waitForFunction(() => saved?.zoom === 16);
  const cdp = await page.context().newCDPSession(page);
  const touch = (type,span) => cdp.send('Input.dispatchTouchEvent', {type,
    touchPoints:span ? [px-span,px+span].map((x,id) => ({x,y:py,id})) : []});
  await touch('touchStart',40);
  await touch('touchMove',80);
  await touch('touchEnd');
  await page.waitForFunction(() => saved?.zoom === 17 && tiles.some(t=>t.z===17));
  assert.ok(Math.abs(anchor(initial)-anchor(await page.evaluate(() => saved))) < 1e-10);
  assert.ok(await page.evaluate(() => tiles.every(t => Number.isInteger(t.z))));
  const beforeDrag = await page.evaluate(() => saved.x);
  await page.mouse.move(px,py);
  await page.mouse.down();
  await page.mouse.move(px+40,py);
  await page.waitForFunction(x => saved.x < x, beforeDrag);
  await page.mouse.up();
  assert.ok(Math.abs(beforeDrag-40/(256*2**17)-await page.evaluate(() => saved.x)) < 1e-10);
  await page.keyboard.press('-');
  await page.waitForFunction(() => saved.zoom === 16);
  await page.keyboard.press('Escape');
  assert.equal(await canvas.evaluate(el => el.dispatchEvent(new WheelEvent('wheel',
    {ctrlKey:true,deltaY:-70,cancelable:true}))), false);
  await page.waitForFunction(() => saved.zoom === 17 && captures > 0);
}
