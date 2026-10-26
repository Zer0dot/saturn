const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const path=require('node:path');

async function runComposerPlaceholder({page,context,check,until,output}) {
  const receipt=[],startUrl=new URL(page.url()),state=await context.storageState();
  startUrl.hash='saturn/new';const url=startUrl.href;
  await check('new-chat prompt fits its first-mounted line box and keeps typed drafts and attachment controls',async()=>{
    for(const [label,viewport,zoom] of [['desktop',{width:1440,height:1000},1],['medium',{width:1174,height:704},1],['narrow',{width:390,height:844},1],['scaled',{width:1440,height:1000},1.5]]){
      const isolated=await context.browser().newContext({storageState:state,viewport});
      try {
        if(viewport.width<900)await isolated.addInitScript(origin=>{if(location.origin===origin)localStorage.setItem('saturn_ui_sidebar_collapsed','true');},startUrl.origin);
        const fresh=await isolated.newPage();await fresh.goto(url);const input=fresh.locator('.cv-composer-text');await input.waitFor();
        await fresh.evaluate(()=>document.fonts.ready);
        await until(()=>fresh.locator('.ui-shell').getAttribute('class'),value=>value.includes('ui-shell-start'),label+' new-chat start');
        assert.equal(await input.getAttribute('placeholder'),'What will you build next?');
        if(zoom!==1)await fresh.evaluate(zoom=>document.documentElement.style.zoom=zoom,zoom);
        const read=()=>input.evaluate(input=>{
          const css=getComputedStyle(input),composer=input.closest('.cv-composer'),box=composer.getBoundingClientRect(),rect=input.getBoundingClientRect(),footer=composer.querySelector('.cv-composer-footer').getBoundingClientRect(),scale=rect.height/input.offsetHeight;
          return{sidebarPreference:localStorage.getItem('saturn_ui_sidebar_collapsed'),viewport:{width:innerWidth,height:innerHeight,dpr:devicePixelRatio,scale:visualViewport?.scale},placeholder:input.placeholder,client:input.clientHeight,scroll:input.scrollHeight,line:parseFloat(css.lineHeight),top:parseFloat(css.paddingTop),bottom:parseFloat(css.paddingBottom),font:css.font,align:css.textAlign,rect:{left:rect.left,top:rect.top,width:rect.width,height:rect.height},composer:{left:box.left,top:box.top,width:box.width,height:box.height},footer:{top:footer.top,height:footer.height},lineCenter:rect.top+(parseFloat(css.paddingTop)+parseFloat(css.lineHeight)/2)*scale,scale};
        });
        const initial=await read();receipt.push({label,initial});await fs.writeFile(path.join(output,'composer-placeholder.json'),JSON.stringify(receipt,null,2));
        assert(initial.client>=initial.line+initial.top+initial.bottom-.5,label+' first-mounted glyph line is not vertically clipped');
        assert(initial.scroll<=initial.client+1,label+' empty textarea has no hidden line content');
        assert.equal(initial.align,'start');
        assert(Math.abs(initial.lineCenter-initial.rect.top-initial.rect.height/2)<=initial.scale,label+' single line is centered in its responsive input row');
        if(viewport.width>640){assert(Math.abs(initial.lineCenter-initial.composer.top-initial.composer.height/2)<=initial.scale,label+' single line is vertically centered');assert(Math.abs(initial.rect.top-initial.footer.top)<=initial.scale,label+' text and controls share their desktop row');}
        await fresh.screenshot({path:path.join(output,`composer-prompt-${label}.png`)});
        await input.fill('gyp typed draft');assert.equal(await input.inputValue(),'gyp typed draft');
        const typed=await read();assert(typed.client>=typed.line+typed.top+typed.bottom-.5);
        await input.fill('First draft line\nSecond draft line\nThird draft line');
        await until(()=>input.evaluate(node=>node.clientHeight),height=>height>typed.client,label+' multiline grows');
        assert.equal(await input.inputValue(),'First draft line\nSecond draft line\nThird draft line');
        await fresh.locator('.cv-file-input').setInputFiles([{name:'prompt-draft.txt',mimeType:'text/plain',buffer:Buffer.from('Unsent prompt attachment')}]);
        await until(()=>fresh.locator('.cv-draft-attachment').allTextContents(),texts=>texts.length===1&&texts[0].includes('Uploaded'),label+' actual attachment completes');
        assert(await fresh.getByRole('button',{name:'Send',exact:true}).isEnabled());
        await fresh.locator('.cv-draft-attachment').getByRole('button',{name:'Remove',exact:true}).click();await fresh.locator('.cv-draft-attachment').waitFor({state:'detached'});
        assert.equal(await input.inputValue(),'First draft line\nSecond draft line\nThird draft line');
        const resize=fresh.getByRole('button',{name:'Composer height',exact:true});await resize.focus();await fresh.keyboard.press('ArrowUp');
        const manual=await read();assert(manual.client>typed.client);await input.fill('');assert.equal((await read()).client,manual.client,'manual sizing survives clearing the draft');
        await fresh.getByRole('button',{name:'Auto size',exact:true}).click();
        const empty=await until(read,value=>value.client===initial.client,label+' clearing restores responsive CSS sizing');
        assert(Math.abs(empty.lineCenter-empty.rect.top-empty.rect.height/2)<=empty.scale,label+' cleared prompt is centered without a resize');
        assert.equal(await input.getAttribute('placeholder'),'What will you build next?');
        Object.assign(receipt[receipt.length-1],{typed,manual,empty,multilineAndAttachments:true});await fs.writeFile(path.join(output,'composer-placeholder.json'),JSON.stringify(receipt,null,2));
      } finally {await isolated.close();}
    }
  });
}
module.exports={runComposerPlaceholder};
