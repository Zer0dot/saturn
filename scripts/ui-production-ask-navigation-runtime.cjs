const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const path=require('node:path');

async function runAskNavigation({page,api,check,until,agent,output,awaitProcessed}) {
  const receipt={boundary:'real ask_agent tool, fork creation, graph REST and ordinary App SSE/reload; only provider response delayed',poses:[]};
  const viewport=page.viewportSize();let target,caller,fork;
  const row=id=>page.locator(`.ui-shell-tree .ui-shell-agent-row[data-agent-id="${id}"]`);
  const graph=()=>api('GET','graph');
  const pose=async label=>{
    const canonical=await graph();assert(canonical.nodes.some(node=>node.id===fork.id&&node.ephemeral_parent_id===target.id),'actual pending fork still exists');
    const expected=canonical.nodes.filter(node=>!node.ephemeral_parent_id).map(node=>node.id).sort();
    await until(()=>page.locator('.ui-shell-tree .ui-shell-agent-row').evaluateAll(nodes=>nodes.map(node=>node.dataset.agentId).sort()),ids=>JSON.stringify(ids)===JSON.stringify(expected),label+' exact normal agent count');
    assert.equal(await row(fork.id).count(),0);assert.equal(await page.locator(`.ui-shell-favorite-row[data-agent-id="${fork.id}"]`).count(),0);
    assert.equal(await row(target.id).count(),1);assert.equal(await row(caller.id).count(),1);
    assert.equal(await page.locator(`.ui-shell-tree-node[data-agent-id="${target.id}"] > .ui-shell-tree-line .ui-shell-branch-toggle`).count(),0,'answer-only helper never increments normal descendant controls');
    receipt.poses.push({label,canonical,visible:expected});
  };
  try {
    await page.setViewportSize({width:1440,height:1000});const expand=page.getByRole('button',{name:'Expand sidebar',exact:true});if(await expand.count())await expand.click();
    target=await api('POST','agents',{title:'UI sidebar Ask fork target'});caller=await api('POST','agents',{title:'UI sidebar Ask caller'});
    await check('actual ask_agent helpers stay out of live and reloaded sidebar, Favorites, counts and agent search',async()=>{
      await row(target.id).click({button:'right'});const menu=page.getByRole('menu');await menu.waitFor();await menu.getByRole('menuitem',{name:'Favorite',exact:true}).click();
      await page.locator(`.ui-shell-favorite-row[data-agent-id="${target.id}"]`).waitFor();
      const sent=await api('POST',`agents/${caller.id}/priority`,{payload:'UI lifecycle sidebar ask target.'});
      fork=await until(async()=>{const state=await graph();return state.nodes.find(node=>node.ephemeral_parent_id===target.id);},Boolean,'real ask_agent creates canonical transient fork');
      receipt.fork=fork;receipt.sent=sent.id;assert.equal(fork.title,target.title,'fork inherits real identity instead of a title heuristic');
      await pose('live-sse');
      await page.getByRole('button',{name:'Find agent',exact:true}).click();const palette=page.locator('.ui-shell-launcher');await palette.waitFor();
      await palette.getByRole('combobox',{name:'Find agent',exact:true}).fill(target.title);
      await until(()=>palette.getByRole('option').count(),count=>count===1,'same-title search includes only ordinary target');
      const option=palette.getByRole('option');assert((await option.getAttribute('id')).endsWith('-'+target.id));
      assert.equal(await page.locator(`[id$="-result-${fork.id}"]`).count(),0);await option.click();
      await until(()=>page.locator('.cv-transcript').getAttribute('id'),id=>id===`production-history-${target.id}`,'ordinary target remains selectable');
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await pose('initial-rest-reload');
      await row(target.id).click();await until(()=>page.locator('.cv-transcript').getAttribute('id'),id=>id===`production-history-${target.id}`,'ordinary target survives initial load');
      await page.screenshot({path:path.join(output,'ask-fork-hidden-sidebar.png')});
      const settled=await until(()=>api('GET',`agents/${fork.id}/history?limit=100&order=asc`),rows=>rows.some(row=>row.role.toLowerCase()==='assistant'&&JSON.stringify(row.content).includes('UI lifecycle sidebar ask waiting.')),'real ephemeral model answer persisted');
      receipt.forkHistory=settled;const canonical=await api('GET',`agents/${fork.id}`);assert.equal(canonical.ephemeral_parent_id,target.id);receipt.completedFork={id:canonical.id,status:canonical.status,ephemeral_parent_id:canonical.ephemeral_parent_id};
      assert.equal(await row(fork.id).count(),0);
      await fs.writeFile(path.join(output,'ask-navigation.json'),JSON.stringify(receipt,null,2));
    });
  } finally {
    for(const owner of [caller,target])if(owner)await api('POST',`agents/${owner.id}/terminate`);
    if(viewport)await page.setViewportSize(viewport);await row(agent.id).click();
    await fs.writeFile(path.join(output,'ask-navigation.json'),JSON.stringify(receipt,null,2));
  }
}
module.exports={runAskNavigation};
