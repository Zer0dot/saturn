const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const path=require('node:path');

async function assertComposerSpacing(page,label,receipt) {
  const measured=await page.evaluate(()=>{
    const node=selector=>document.querySelector(selector),box=element=>{const r=element.getBoundingClientRect();return{left:r.left,top:r.top,right:r.right,bottom:r.bottom,width:r.width,height:r.height};};
    const outer=node('.ui-shell-conversation'),section=node('.ui-shell-conversation > section.ui-conversation'),composer=node('.ui-shell-composer'),port=node('.cv-transcript'),content=node('.cv-transcript-content'),jump=node('.cv-jump'),button=jump?.querySelector('button');
    const rect=button?.getBoundingClientRect();
    return{viewport:{width:innerWidth,height:innerHeight,scale:visualViewport?.scale,dpr:devicePixelRatio},outer:box(outer),section:box(section),composer:box(composer),port:box(port),content:box(content),margin:getComputedStyle(outer).marginBottom,readingPadding:getComputedStyle(port).paddingBottom,jump:jump&&box(jump),hit:rect&&document.elementFromPoint(rect.x+rect.width/2,rect.y+rect.height/2)===button,horizontal:document.documentElement.scrollWidth-innerWidth};
  });
  assert(Math.abs(measured.outer.bottom-measured.section.bottom)<=1,'direct transcript section fills its outer slot');
  assert(Math.abs(measured.composer.top-measured.outer.bottom)<=1,'no duplicate external margin above composer');
  assert.equal(measured.margin,'0px');assert(measured.horizontal<=1);assert(measured.composer.bottom<=measured.viewport.height);
  assert(Math.abs(measured.content.left-measured.composer.left)<=1);assert(Math.abs(measured.content.width-measured.composer.width)<=1);
  if(measured.jump){assert(Math.abs(measured.jump.left+measured.jump.width/2-measured.composer.left-measured.composer.width/2)<=1);assert.equal(measured.hit,true);assert(measured.jump.bottom<=measured.composer.top);}
  receipt.push({label,...measured});return measured;
}

async function runComposerSpacing({page,api,check,until,agent,output,awaitProcessed}) {
  const receipt=[],viewport=page.viewportSize();let target;
  const capture=async label=>{
    await page.waitForTimeout(150);await assertComposerSpacing(page,label,receipt);
    await fs.writeFile(path.join(output,'composer-spacing.json'),JSON.stringify(receipt,null,2));
    await page.screenshot({path:path.join(output,`composer-spacing-${label}.png`)});
  };
  try {
    await check('composer and transcript meet at the canonical edge through human-answer and composer resizing',async()=>{
      await page.setViewportSize({width:1440,height:900});target=await api('POST','agents',{title:'UI composer spacing human target'});
      await page.locator(`.ui-shell-agent-row[data-agent-id="${target.id}"]`).click();
      await until(()=>page.locator('.cv-transcript').getAttribute('id'),id=>id===`production-history-${target.id}`,'spacing target selected');
      const sent=await api('POST',`agents/${target.id}/priority`,{payload:'UI lifecycle sidebar fade history.'});await awaitProcessed(sent.id);
      await until(()=>page.locator('.cv-transcript').innerText(),text=>text.includes('Section-39'),'spacing long history');await capture('ordinary');
      await require('./ui-production-composer-growth-runtime.cjs').assertComposerGrowth({page,until,receipt});
      const question=await api('POST',`agents/${target.id}/priority`,{payload:'UI lifecycle ordinary callback.'});await awaitProcessed(question.id);
      const request=page.locator('.cv-request').filter({hasText:'Choose a color'});await request.waitFor();
      const answer=request.getByRole('textbox',{name:'Answer: Add a note',exact:true});await answer.fill('An unsent human answer draft');await capture('human-pending');
      const answerBox=await answer.boundingBox();await page.mouse.move(answerBox.x+answerBox.width-3,answerBox.y+answerBox.height-3);await page.mouse.down();await page.mouse.move(answerBox.x+answerBox.width-3,answerBox.y+answerBox.height+130);await page.mouse.up();await capture('human-native-resize');
      const input=page.locator('.cv-composer-text');await input.fill(Array.from({length:14},(_,i)=>'Unsent composer line '+i).join('\n'));await capture('tall-composer');
      const resize=page.getByRole('button',{name:'Composer height',exact:true});await resize.focus();for(let i=0;i<5;i++)await page.keyboard.press('ArrowUp');await capture('manual-composer');
      await page.getByRole('button',{name:'Auto size',exact:true}).click();
      await page.locator('.cv-file-input').setInputFiles([{name:'spacing-one.txt',mimeType:'text/plain',buffer:Buffer.from('one')},{name:'spacing-two.txt',mimeType:'text/plain',buffer:Buffer.from('two')}]);
      await until(()=>page.locator('.cv-draft-attachment').count(),count=>count===2,'two actual attachments');
      await until(()=>page.locator('.cv-draft-attachment').allTextContents(),texts=>texts.every(text=>text.includes('Uploaded')),'attachment uploads complete');await capture('human-files');
      const transcript=page.locator('.cv-transcript'),box=await transcript.boundingBox();await page.mouse.move(box.x+box.width/2,box.y+box.height/2);await page.mouse.wheel(0,-650);await until(()=>page.getByRole('button',{name:'Jump to latest',exact:true}).count(),n=>n===1,'reading Jump visible');await capture('reading-jump');
      for(const [label,size] of [['medium',{width:1174,height:704}],['narrow',{width:390,height:844}]]){
        await page.setViewportSize(size);
        if(await page.getByRole('button',{name:'Close navigation',exact:true}).count())await page.getByRole('button',{name:'Collapse sidebar',exact:true}).click();
        await until(()=>page.locator('.ui-shell-main').evaluate(node=>node.inert),value=>!value,'spacing click pose explicitly closes the remembered navigation overlay');
        await capture(label);
      }
      assert.equal(await answer.inputValue(),'An unsent human answer draft');assert.equal(await page.locator('.cv-draft-attachment').count(),2);
      await page.getByRole('button',{name:'Jump to latest',exact:true}).click();
      while(await page.locator('.cv-draft-attachment').count()){const before=await page.locator('.cv-draft-attachment').count();await page.locator('.cv-draft-attachment').first().getByRole('button',{name:'Remove',exact:true}).click();await until(()=>page.locator('.cv-draft-attachment').count(),count=>count===before-1,'exactly one draft attachment removed');}
      await input.fill('');await request.getByRole('button',{name:'Amber',exact:true}).click();await request.getByRole('button',{name:'Submit answer',exact:true}).click();await request.waitFor({state:'detached'});await capture('human-resolved');
    });
  } finally {
    if(target?.id)await api('POST',`agents/${target.id}/terminate`);
    if(viewport)await page.setViewportSize(viewport);
    await page.locator(`.ui-shell-agent-row[data-agent-id="${agent.id}"]`).first().click();
    await fs.writeFile(path.join(output,'composer-spacing.json'),JSON.stringify(receipt,null,2));
  }
}
module.exports={assertComposerSpacing,runComposerSpacing};
