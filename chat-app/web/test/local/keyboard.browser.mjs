import {afterAll,beforeAll,expect,test} from 'vitest';
import {dom,frame,launch,openChannel,openThread,postSelector,waitForPost,withChat} from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const desktop={viewport:{width:1280,height:800}};
const launcher=page=>page.locator('#open-picker'), picker=page=>page.locator('#picker'), search=page=>page.locator('#picker-search');
const row=(page,id)=>page.locator(`#channels [data-channel="${id}"]`);
const draft=(page,pane='channel')=>page.locator(`#${pane}-form textarea`);
const focused=loc=>loc.evaluate(node=>node===document.activeElement);
const ready=(page,pane='home')=>dom(page,`#app[data-phase="live"][data-pane="${pane}"]`);
const recipient='learning/subject-tutor', newRow=`${recipient}+owner`;
const firstContact=page=>picker(page).getByRole('option',{name:/learning\/subject-tutor.*Message person/i});
const directoryCalls=server=>server.frames.filter(f=>f.method==='agent.list').length;
const sent=server=>server.frames.filter(f=>f.method==='channel.post'||/^msg\./.test(f.method??''));

async function platform(page,name) {
  const cdp=await page.context().newCDPSession(page);
  await cdp.send('Emulation.setUserAgentOverride',{userAgent:await page.evaluate(()=>navigator.userAgent),platform:name});
  await page.addInitScript(()=>window.addEventListener('keydown',e=>{
    if(e.key.toLowerCase()==='k') window.lastK={trusted:e.isTrusted,repeat:e.repeat,prevented:e.defaultPrevented};
  }));
  return cdp;
}
const lastK=page=>page.evaluate(()=>window.lastK);
async function pressOpen(page,from,chord) {
  await from.press(chord);
  expect(await picker(page).isVisible(),`${chord} opens the existing picker`).toBe(true);
  expect(await lastK(page)).toEqual({trusted:true,repeat:false,prevented:true});
  expect(await focused(search(page))).toBe(true);
}
async function native(page,from,chord) {
  await from.press(chord);
  expect(await lastK(page),chord).toMatchObject({trusted:true,prevented:false});
  expect(await picker(page).isVisible(),chord).toBe(false);
}

async function tutorMatches(page) {
  await search(page).fill('tutor');await firstContact(page).waitFor();
  return picker(page).getByRole('option').allTextContents();
}
async function close(page) {
  // Chromium's native search field clears a nonempty query before dialog cancel.
  const field=search(page);
  if(await field.inputValue()) {await field.press('Escape');expect(await field.inputValue()).toBe('');}
  await field.press('Escape');await picker(page).waitFor({state:'hidden'});
}

test.each(['fresh Home','static heading in chat'])('K1 opens from the unfocused page: %s',surface=>withChat(browser,async(page,server)=>{
  const home=surface==='fresh Home', chord=home?'Control+k':'Meta+k';
  await platform(page,home?'Linux x86_64':'MacIntel');
  if(home) {await page.goto(server.origin);await ready(page);}
  else {await openChannel(page,server);await page.getByRole('heading',{name:'atm',exact:true}).click();}
  expect(await page.evaluate(()=>document.activeElement===document.body)).toBe(true);
  await page.keyboard.press(chord);
  expect(await picker(page).isVisible()).toBe(true);
  expect(await lastK(page)).toEqual({trusted:true,repeat:false,prevented:true});
  expect(await focused(search(page))).toBe(true);
  await close(page);expect(await focused(launcher(page))).toBe(true);
},desktop));

const view=page=>page.evaluate(()=>history.state.view);
async function watchKeys(page) {
  await page.addInitScript(()=>window.addEventListener('keydown',e=>{window.lastKey=[e.key,e.defaultPrevented,e.repeat];}));
}
async function key(page,chord,accepted) {
  await page.keyboard.press(chord);
  expect(await page.evaluate(()=>window.lastKey),chord).toEqual([chord.split('+').at(-1),accepted,false]);
}

test('K2 follows rendered conversation order and preserves drafts',()=>withChat(browser,async(page,server)=>{
  const lead='demo/lead+owner', chief='demo/chief+owner', system='owner+system', backstage='demo/lead+demo/worker';
  let sections=[{id:'00000000-0000-4000-8000-000000000001',name:'Work',channels:[lead]},
    {id:'00000000-0000-4000-8000-000000000002',name:'Later',channels:[chief]}];
  await page.route('**/settings/sections',r=>r.fulfill({json:{revision:1,sections}}));
  await page.route('**/settings/archive',r=>r.fulfill({json:{revision:1,archived:[system]}}));
  await watchKeys(page);await openChannel(page,server,lead);
  const input=draft(page), log=page.locator('#channel-log'), later=page.locator('[data-user-section$="2"] .sect');
  const expectChat=async id=>expect(await view(page)).toMatchObject({pane:'channel',channel:id});
  await input.fill('Keep this draft');await input.evaluate(n=>n.setSelectionRange(5,9));
  await key(page,'Alt+ArrowDown',false);await expectChat(lead);
  await later.click();await row(page,lead).focus();await key(page,'Alt+ArrowUp',false); // First visible chat: no wrap.
  await key(page,'Alt+ArrowDown',true);await expectChat('demo');expect(await focused(input)).toBe(true);
  await key(page,'Alt+ArrowDown',false); // Both disclosures are closed; skip their rows, no wrap.
  await key(page,'Alt+ArrowUp',true);await expectChat(lead);
  expect(await input.evaluate(n=>[n.value,n.selectionStart,n.selectionEnd])).toEqual(['Keep this draft',5,9]);
  await page.goBack();await expectChat('demo');expect(await focused(input)).toBe(true);

  // Change section order in a real refresh between key presses; the current chat, not the key target, anchors the step.
  sections=sections.toReversed();await page.context().setOffline(true);await dom(page,'#app[data-phase=offline]');
  await page.context().setOffline(false);await dom(page,'#channels > [data-user-section$="2"]:first-child');await ready(page,'channel');
  await later.click();await log.focus();await key(page,'Alt+ArrowUp',true);await expectChat(lead);
  await row(page,'demo').focus();await key(page,'Alt+ArrowUp',true);await expectChat(chief);
  await later.click();await key(page,'Alt+ArrowDown',false);await expectChat(chief); // Active row now folded out.
  await row(page,'demo').click();const behind=page.getByText('Behind the scenes · #demo',{exact:true});
  await behind.click();await input.focus();await key(page,'Alt+ArrowDown',true);await expectChat(backstage);
  expect(await focused(page.locator('#channel-title'))).toBe(true);
  await page.locator('#archived summary').click();await row(page,system).waitFor();await key(page,'Alt+ArrowDown',true);await expectChat(system);
  await key(page,'Alt+ArrowDown',false);expect(await row(page,system).isVisible()).toBe(true);
  await row(page,'demo').click();const root=server.fake.inject('demo','Switch out of this thread');server.fake.inject('demo','Reply',{thread:root.id});
  await openThread(page,root.id);const reply=draft(page,'thread');await reply.focus();await key(page,'Alt+ArrowDown',true);await expectChat(backstage);
  await page.goBack();await ready(page,'thread');expect(await focused(reply)).toBe(true);
  expect(server.http.filter(r=>r.method==='PUT')).toEqual([]);expect(sent(server)).toEqual([]);
},desktop));

test('K2 leaves reserved keys, hidden rails and unlisted first contacts alone',async()=>{
  await withChat(browser,async(page,server)=>{
    await platform(page,'MacIntel');await watchKeys(page);server.fake.directory();await openChannel(page,server);
    const input=draft(page), log=page.locator('#channel-log');await input.focus();await key(page,'Alt+ArrowDown',false); // Option+Arrow edits text even when empty.
    await log.focus();for(const chord of ['Alt+Shift+ArrowDown','Control+Alt+ArrowDown','Meta+Alt+ArrowDown']) await key(page,chord,false);
    for(const flags of [{isComposing:true},{keyCode:229},{modifierAltGraph:true}]) expect(await log.evaluate((n,flags)=>
      n.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowDown',altKey:true,bubbles:true,cancelable:true,...flags})),flags)).toBe(true);
    await log.evaluate(n=>n.addEventListener('keydown',function stop(e){if(e.key==='ArrowDown'){e.preventDefault();n.removeEventListener('keydown',stop);}}));
    await key(page,'Alt+ArrowDown',true);expect((await view(page)).channel).toBe('demo');
    await page.keyboard.down('ArrowDown');await page.keyboard.down('Alt');await page.keyboard.down('ArrowDown');await page.keyboard.up('ArrowDown');await page.keyboard.up('Alt');
    expect(await page.evaluate(()=>window.lastKey)).toEqual(['ArrowDown',false,true]);
    await page.setViewportSize({width:412,height:915});expect(await row(page,'demo').isVisible()).toBe(false);await key(page,'Alt+ArrowDown',false);
    await page.setViewportSize(desktop.viewport);await page.locator('#open-picker').click();await tutorMatches(page);await key(page,'Alt+ArrowDown',false);
    await firstContact(page).click();await page.getByText(`To: ${recipient}`,{exact:true}).waitFor();await log.focus();await key(page,'Alt+ArrowDown',false);
    expect(await row(page,newRow).count()).toBe(0);await page.goBack();await page.goBack();await ready(page);await page.locator('#open-settings').click();await key(page,'Alt+ArrowDown',false);
  },desktop);
  await withChat(browser,async(page,server)=>{
    await watchKeys(page);const root=server.fake.inject('demo','Coarse pointer thread');server.fake.inject('demo','Reply',{thread:root.id});
    await openChannel(page,server);await openThread(page,root.id);await key(page,'Escape',false);await key(page,'Alt+ArrowDown',false);
    expect((await view(page)).pane).toBe('thread');
  },{viewport:{width:412,height:915},isMobile:true,hasTouch:true});
});

test('K2 Escape closes a popup before a fresh press closes the thread',()=>withChat(browser,async(page,server)=>{
  await page.route('**/settings/archive',r=>r.fulfill({json:{revision:0,archived:[]}}));
  const root=server.fake.inject('demo','Thread for keyboard layers',{author:'owner',attachments:['/fixture/notes.txt']}),
    own=server.fake.inject('demo','Owner reply',{thread:root.id,author:'owner'});
  await page.route('**/file?*',r=>r.fulfill({body:'Fixture preview',contentType:'text/plain'}));
  await watchKeys(page);await page.goto(`${server.origin}/#c=demo&t=${root.id}`);await ready(page,'thread');
  const reply=draft(page,'thread'), main=draft(page), attach=page.locator('#thread-form .attach-plus'), choices=page.locator('#thread-form .attach-choices');
  await reply.fill('@');await page.locator('#thread-mentions').waitFor();await key(page,'Escape',true);
  expect(await page.locator('#thread-mentions').isVisible()).toBe(false);await ready(page,'thread');
  await reply.fill('Draft reply');await main.fill('Channel draft');await attach.click();await choices.getByRole('button',{name:'Files'}).focus();
  await key(page,'Escape',true);expect(await focused(attach)).toBe(true);expect(await choices.isVisible()).toBe(false);
  await attach.click();await main.focus();await key(page,'Alt+ArrowDown',false);
  await page.keyboard.down('Escape');expect(await choices.isVisible(),'dismiss Attach even after focus leaves its composer').toBe(false);
  expect(await focused(attach)).toBe(true);await page.keyboard.down('Escape');await page.keyboard.up('Escape');
  expect(await page.evaluate(()=>window.lastKey)).toEqual(['Escape',false,true]);await ready(page,'thread');
  const mainAttach=page.locator('#channel-form .attach-plus');await attach.click();await mainAttach.click();await main.focus();
  await key(page,'Escape',true);expect(await focused(mainAttach)).toBe(true);expect(await choices.isVisible()).toBe(true);
  await page.locator('#channel-log').focus();await key(page,'Escape',true);expect(await focused(attach)).toBe(true);await ready(page,'thread');
  await reply.focus();await key(page,'Control+k',true);await close(page);await ready(page,'thread');
  await row(page,'demo/lead+owner').press('Shift+F10');const sectionSheet=page.locator('#section-editor');await sectionSheet.waitFor();
  await page.keyboard.press('Escape');await sectionSheet.waitFor({state:'hidden'});await ready(page,'thread');
  const q=server.fake.inject('demo','Keyboard decision',{kind:'question'});server.fake.ask(q.body,true,{channel:'demo',post_id:q.id});
  const question=await waitForPost(page,q.id);await question.getByRole('button',{name:'Overrule: Second sample',exact:true}).click();
  const confirm=page.locator('#decision-confirm');await confirm.waitFor();await page.keyboard.press('Escape');await confirm.waitFor({state:'hidden'});await ready(page,'thread');
  const rootRow=await waitForPost(page,root.id), file=rootRow.getByRole('button',{name:/^notes\.txt/});await file.click();
  const viewer=page.locator('#photo-view');await viewer.waitFor();await page.keyboard.press('Escape');await viewer.waitFor({state:'hidden'});await ready(page,'thread');
  await rootRow.getByRole('button',{name:'Message actions'}).press('Enter');await page.locator('#message-actions').getByRole('button',{name:'Edit',exact:true}).click();
  const rootEditor=rootRow.getByRole('textbox',{name:'Edit message'});await rootEditor.press('Escape');expect(await rootEditor.isVisible()).toBe(true);
  await rootRow.getByRole('button',{name:'Cancel'}).click();await ready(page,'thread');
  const article=await waitForPost(page,own.id,'replies'), actions=page.locator('#message-actions'), trigger=article.getByRole('button',{name:'Message actions'});
  await trigger.press('Enter');await actions.waitFor();await page.keyboard.press('Escape');await actions.waitFor({state:'hidden'});await ready(page,'thread');
  await trigger.press('Enter');await actions.getByRole('button',{name:'Remove',exact:true}).click();
  await page.keyboard.press('Escape');await page.locator('#decision-confirm').waitFor({state:'hidden'});await ready(page,'thread');
  await trigger.press('Enter');await actions.getByRole('button',{name:'Edit',exact:true}).click();
  const editor=article.getByRole('textbox',{name:'Edit message'});await editor.fill('Not saved');await key(page,'Escape',false);await key(page,'Alt+ArrowUp',false);
  expect(await editor.inputValue()).toBe('Not saved');await article.getByRole('button',{name:'Cancel'}).click();
  expect(server.frames.filter(f=>['channel.remove','channel.edit','decision.resolve'].includes(f.method))).toEqual([]);
  await page.locator('#channel-log').focus();await key(page,'Escape',true);await ready(page,'channel');expect(await focused(main)).toBe(true);
  expect(await main.inputValue()).toBe('Channel draft');await key(page,'Escape',false);await ready(page,'channel');
  await openThread(page,root.id);expect(await reply.inputValue()).toBe('Draft reply');await page.locator('#thread-back').click();await ready(page,'channel');
  expect(await focused(main)).toBe(true);expect(sent(server)).toEqual([]);
  await page.locator('#open-details').click();await ready(page,'details');await file.click();
  await viewer.waitFor();await page.keyboard.press('Escape');await viewer.waitFor({state:'hidden'});await ready(page,'details');
  await key(page,'Escape',true);await ready(page,'channel');expect(await focused(page.locator('#open-details'))).toBe(true);
},desktop));

const logOf=(page,name)=>page.locator(`#${name}-log`);
const actionsOf=page=>page.getByRole('dialog',{name:'Message actions'});
async function enterLog(page,log,article) {
  await log.focus();await key(page,'Enter',true);expect(await focused(article)).toBe(true);
}

test('K4 enters a focused log and opens actions on its exact row',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Keyboard root'), shared=server.fake.inject('demo','Two copies',{thread:root.id,also_in_chat:true}),
    last=server.fake.inject('demo','Thread only',{thread:root.id});
  await watchKeys(page);await openChannel(page,server);await openThread(page,root.id);
  const log=logOf(page,'thread'), first=await waitForPost(page,root.id,'replies'), middle=await waitForPost(page,shared.id,'replies'),
    newest=await waitForPost(page,last.id,'replies'), duplicate=await waitForPost(page,shared.id), sheet=actionsOf(page);
  await enterLog(page,log,newest);await page.keyboard.press('ArrowDown');expect(await focused(newest)).toBe(true);
  await page.keyboard.down('ArrowUp');expect(await focused(middle)).toBe(true);
  await page.keyboard.down('ArrowUp');await page.keyboard.up('ArrowUp');expect(await focused(first)).toBe(true);
  await page.keyboard.press('ArrowUp');expect(await focused(first)).toBe(true);
  await key(page,'ArrowDown',true);expect(await focused(middle)).toBe(true);
  await middle.evaluate(n=>getSelection().selectAllChildren(n.querySelector('.body')));await key(page,'Escape',false);
  expect((await view(page)).pane).toBe('thread');await page.evaluate(()=>getSelection().removeAllRanges());
  expect(server.frames.filter(f=>f.method==='channel.history'&&f.params.before&&f.params.limit!==1)).toEqual([]);
  await page.keyboard.down('Enter');expect(await sheet.isVisible()).toBe(true);
  expect(await sheet.getByRole('button',{name:'Reply in thread'}).count()).toBe(0);
  expect(await duplicate.locator('.message-trigger').getAttribute('aria-expanded')).toBe('false');
  await page.keyboard.down('Enter');await page.keyboard.up('Enter');expect(await sheet.isVisible()).toBe(true);
  expect(server.frames.filter(f=>/^channel\.(react|edit|remove|post)$/.test(f.method))).toEqual([]);
  await page.keyboard.press('Escape');expect(await focused(middle)).toBe(true);
  await key(page,'Shift+F10',true);expect(await sheet.isVisible()).toBe(true);
  await page.keyboard.press('Tab');expect(await focused(sheet.getByRole('button',{name:'Check mark'}))).toBe(true);
  await page.keyboard.press('Enter');await middle.getByRole('button',{name:'Check mark, 1'}).waitFor();
  expect(server.frames.filter(f=>f.method==='channel.react').map(f=>f.params)).toEqual([{post:shared.id,emoji:'✅'}]);
  // Resolve the row and focus together: the reaction refresh can replace the article.
  expect(await middle.and(page.locator(':focus')).count()).toBe(1);await key(page,'Escape',true);expect(await focused(log)).toBe(true);
  await key(page,'Escape',true);await ready(page,'channel');expect(await focused(draft(page))).toBe(true);
},desktop));

test('K4 restores only the browsing copy after a list patch or fallback',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Root for scope'), shared=server.fake.inject('demo','Shared row',{thread:root.id,also_in_chat:true});
  await watchKeys(page);await openChannel(page,server);await openThread(page,root.id);
  const main=logOf(page,'channel'), row=await waitForPost(page,shared.id), duplicate=await waitForPost(page,shared.id,'replies');
  await main.evaluate(n=>n.scrollTop=n.scrollHeight);await enterLog(page,main,row);
  server.fake.reactAs(shared.id,'👍','demo/worker');await row.getByRole('button',{name:'Thumbs up, 1'}).waitFor();
  expect(await focused(row)).toBe(true);const added=server.fake.inject('demo','New neighbor');await waitForPost(page,added.id);
  expect(await focused(row)).toBe(true);await key(page,'Enter',true);
  server.fake.inject('demo','Another row while actions open');await page.getByText('Another row while actions open',{exact:true}).waitFor();
  expect(await focused(actionsOf(page).getByRole('button',{name:'Thumbs up, 1'}))).toBe(true);
  server.fake.reactAs(shared.id,'👀','demo/worker');await row.getByRole('button',{name:'Eyes, 1'}).waitFor();
  expect(await actionsOf(page).isVisible()).toBe(false);expect(await focused(row)).toBe(true);
  // Downgrade the expanded-history capability; this removes the main copy but not the reply.
  const call=server.fake.call;server.fake.call=(method,p)=>method==='channel.history'&&p.include_shared_replies?
    {error:{code:'invalid_params',message:'No expanded history'}}:call(method,p);
  server.disconnect();await row.waitFor({state:'detached'});expect(await duplicate.isVisible()).toBe(true);
  expect(await focused(main)).toBe(true);await key(page,'ArrowUp',false);
},desktop));

test('K4 selects the latest intersecting row, otherwise the nearest loaded committed row',()=>withChat(browser,async(page,server)=>{
  await page.addInitScript(()=>localStorage.setItem('atm-chat-outbox-1',JSON.stringify([['demo','unsettled','Parked',null,null,null,null,true]])));
  await watchKeys(page);await openChannel(page,server);await dom(page,'#posts .outbox');const log=logOf(page,'channel');
  const last=page.locator('#posts [data-post-id]').last(), first=page.locator('#posts [data-post-id]').first();await last.waitFor();
  // Settle fonts, then the viewport resize from focusing the log, before placing the partial row.
  const partial=page.locator('#posts [data-post-id]').nth(33);await page.keyboard.press('Shift');await frame(page);
  await partial.evaluate(async n=>{
    const log=n.closest('.log');log.focus({preventScroll:true});
    await new Promise(done=>requestAnimationFrame(()=>requestAnimationFrame(done)));
    log.scrollTop+=n.getBoundingClientRect().top+4-log.getBoundingClientRect().bottom;
  });
  await frame(page); // The scroll event saves the new bookmark before Enter.
  expect(await partial.evaluate(n=>{
    const edge=n.closest('.log').getBoundingClientRect().bottom, row=n.getBoundingClientRect();
    return row.top<edge&&row.bottom>edge;
  }),'the fixture row still intersects the bottom edge before Enter').toBe(true);
  await key(page,'Enter',true);expect(await focused(partial)).toBe(true);
  await key(page,'ArrowDown',true);await frame(page);
  expect(await page.locator('#posts [data-post-id]').nth(34).evaluate(n=>n.getBoundingClientRect().bottom<=n.closest('.log').getBoundingClientRect().bottom+1)).toBe(true);
  await key(page,'Escape',true);await frame(page);
  // A tall Load older control, then a tall outbox: no intersecting article at either extreme.
  await log.evaluate(n=>{for(const tall of n.querySelectorAll('#older,.outbox')) tall.style.minHeight='200vh';n.scrollTop=0;});await frame(page);
  await enterLog(page,log,first);await key(page,'Escape',true);await frame(page);
  await log.evaluate(n=>n.scrollTop=n.scrollHeight);await frame(page);
  await enterLog(page,log,last);await page.keyboard.press('ArrowDown');expect(await focused(last)).toBe(true);
  expect(server.frames.filter(f=>f.method==='channel.history'&&f.params.before)).toEqual([]);
},desktop));

test('K4 leaves ordinary focus, selection, nested controls and Tab alone; hints are focus-only',()=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo','Keyboard message with [a reference](https://fixture.invalid/doc).',{author:'owner'});
  await watchKeys(page);await openChannel(page,server);const log=logOf(page,'channel'), article=await waitForPost(page,own.id);
  await article.focus();await key(page,'ArrowUp',false);await key(page,'Enter',false);
  await log.focus();for(const c of ['Shift+Enter','Control+Enter','Alt+Enter']) await key(page,c,false);
  for(const flags of [{isComposing:true},{keyCode:229},{modifierAltGraph:true}]) expect(await log.evaluate((n,f)=>
    n.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true,cancelable:true,...f})),flags)).toBe(true);
  await page.emulateMedia({forcedColors:'active'});await page.keyboard.press('Shift');
  const described=loc=>loc.evaluate(n=>{const hint=document.getElementById(n.getAttribute('aria-describedby'));return hint?.checkVisibility()?hint.textContent:null;});
  expect(await described(log)).toBe('Enter to browse messages');await enterLog(page,log,article);
  for(const chord of ['Control+Shift+F10','Alt+Shift+F10']) {await key(page,chord,false);expect(await actionsOf(page).isVisible()).toBe(false);}
  await article.evaluate(n=>n.addEventListener('keydown',e=>e.preventDefault(),{capture:true,once:true}));await key(page,'ArrowUp',true);expect(await focused(article)).toBe(true);
  expect(await described(article)).toBe('↑ ↓ move · E edit · Enter actions · Esc back');expect(await described(log)).toBeNull();
  expect(await article.evaluate(n=>[n.tabIndex,getComputedStyle(n).outlineStyle])).toEqual([-1,'solid']);
  await article.evaluate(n=>getSelection().selectAllChildren(n.querySelector('.body')));await key(page,'Enter',false);
  expect(await page.evaluate(()=>getSelection().toString())).toContain('Keyboard message');await page.evaluate(()=>getSelection().removeAllRanges());
  await page.keyboard.press('Tab');expect(await focused(article.getByRole('link',{name:'a reference'}))).toBe(true);
  await key(page,'ArrowDown',false);await article.focus();await key(page,'Enter',false);expect(await described(article)).toBeNull();
  await enterLog(page,log,article);await article.locator('.body').click();await key(page,'ArrowUp',false);
  await page.locator('#open-details').click();await logOf(page,'details').focus();await key(page,'Enter',false);
},desktop));

test.each([false,true])('K4 restores Home focus when its browsing log folds (sheet: %s)',sheet=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo','Retained on desktop Home',{author:'owner'});
  await watchKeys(page);await openChannel(page,server);await waitForPost(page,own.id);
  await page.goBack();await ready(page,'home');expect(await view(page)).toMatchObject({pane:'home',channel:'demo'});
  const main=logOf(page,'channel'), article=await waitForPost(page,own.id);
  await main.focus();await page.keyboard.press('Shift');await frame(page);
  await main.evaluate(n=>n.scrollTop=n.scrollHeight);await enterLog(page,main,article);
  if(sheet) {await key(page,'Enter',true);await actionsOf(page).waitFor();}
  await page.setViewportSize({width:412,height:915});await frame(page);
  expect(await main.isVisible()).toBe(false);expect(await actionsOf(page).isVisible()).toBe(false);
  const settings=page.locator('#open-settings');expect(await settings.isVisible()).toBe(true);expect(await focused(settings)).toBe(true);
},desktop));

test.each([['thread',false],['details',false],['details',true]])('K4 yields to the visible %s heading when the browsing log folds away (sheet: %s)',(pane,sheet)=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Root with a reply'), shared=server.fake.inject('demo','Shared before fold',{thread:root.id,also_in_chat:true});
  await watchKeys(page);await openChannel(page,server);if(pane==='thread') await openThread(page,root.id);else await page.locator('#open-details').click();
  const main=logOf(page,'channel'), copy=await waitForPost(page,shared.id);
  await main.evaluate(n=>n.scrollTop=n.scrollHeight);await enterLog(page,main,copy);if(sheet) await key(page,'Enter',true);
  await page.setViewportSize({width:700,height:800});
  await dom(page,'#thread-back[aria-label="Back"]');await frame(page);
  expect(await main.isVisible()).toBe(false);expect(await focused(page.locator(`#${pane}-title`))).toBe(true);
  await page.setViewportSize(desktop.viewport);await copy.focus();await key(page,'ArrowDown',false);
},desktop));

test.each([false,true])('K4 lets a fresh decision link in the same slot supersede browsing (sheet: %s)',sheet=>withChat(browser,async(page,server)=>{
  const q=server.fake.inject('demo','Linked decision to revisit',{kind:'question'}), id=server.fake.ask(q.body,true,{channel:'demo',post_id:q.id});
  for(let i=0;i<38;i++) server.fake.inject('demo',`Spacer post ${i}`);
  const other=server.fake.inject('demo','Unrelated row to browse',{author:'owner'}), target=`#posts article[data-post-id="${q.id}"]`;
  await watchKeys(page);await page.goto(`${server.origin}/#d=${id}`);await dom(page,`${target}[data-focus=true]:focus`);
  const slot=()=>page.evaluate(()=>history.state), entry=await slot(), linked=page.locator(target);
  expect(entry).toMatchObject({post:q.id,view:{pane:'channel',channel:'demo'}});
  const main=logOf(page,'channel'), article=await waitForPost(page,other.id), intersects=()=>linked.evaluate(n=>{
    const box=n.closest('.log').getBoundingClientRect(), row=n.getBoundingClientRect();return row.top<box.bottom&&row.bottom>box.top;
  });
  await main.focus();await page.keyboard.press('Shift');await frame(page);
  await main.evaluate(n=>n.scrollTop=n.scrollHeight);await frame(page);await enterLog(page,main,article);
  expect(await intersects()).toBe(false);
  if(sheet) {await key(page,'Enter',true);await actionsOf(page).waitFor();}
  await page.evaluate(id=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:`d=${id}`}})),id);
  await dom(page,`${target}[data-focus=true]`);expect(await slot()).toEqual(entry);
  if(await actionsOf(page).isVisible()) {await page.keyboard.press('Escape');await actionsOf(page).waitFor({state:'hidden'});}
  await frame(page);
  expect(await focused(linked)).toBe(true);expect(await article.getAttribute('aria-describedby')).toBeNull();
  expect(await intersects(),'the distant link remains visible after the browse hint disappears').toBe(true);
  await key(page,'Enter',false);expect(await actionsOf(page).isVisible()).toBe(false);
},desktop));

test('K4 keeps a row revealed after a larger thread hint wraps without moving the channel bookmark',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Root for the hint reveal');let last;
  for(let i=0;i<44;i++) last=server.fake.inject('demo',`Reply ${i}`,{thread:root.id});
  await watchKeys(page);await openChannel(page,server);await openThread(page,root.id);await waitForPost(page,last.id,'replies');
  const main=logOf(page,'channel'), thread=logOf(page,'thread'), article=page.locator('#replies article[data-post-id]').nth(24);
  await page.evaluate(()=>{for(const hint of document.querySelectorAll('.browse-log,.browse-row')) hint.style.fontSize='30px';});
  await thread.focus();await page.keyboard.press('Shift');await frame(page);
  await main.evaluate(n=>{n.scrollTop=(n.scrollHeight-n.clientHeight)/2;});
  await article.evaluate(n=>{const log=n.closest('.log');log.scrollTop+=n.getBoundingClientRect().top+4-log.getBoundingClientRect().bottom;});
  await frame(page);
  const metrics=()=>article.evaluate(n=>{
    const box=n.closest('.log').getBoundingClientRect(), row=n.getBoundingClientRect();
    return {top:row.top-box.top,bottom:row.bottom-box.bottom,partial:row.top-box.bottom,
      enter:document.getElementById('thread-log-enter').offsetHeight,move:document.getElementById('thread-log-move').offsetHeight};
  });
  const before=await metrics(), channelTop=()=>main.evaluate(n=>n.scrollTop), saved=await channelTop();
  expect(before.partial).toBeLessThan(0);expect(before.partial).toBeGreaterThan(-6);expect(saved).toBeGreaterThan(0);
  await key(page,'Enter',true);expect(await focused(article)).toBe(true);await frame(page);
  const after=await metrics();expect(after.move).toBeGreaterThan(before.enter);
  expect(after.top,'the focused row stays revealed after observers and paint').toBeGreaterThanOrEqual(-1);
  expect(after.bottom).toBeLessThanOrEqual(1);
  expect(await channelTop()).toBe(saved);
  const patch=server.fake.inject('demo','Later channel frame');await waitForPost(page,patch.id);await frame(page);
  expect(await channelTop(),'repainting the channel still uses its original bookmark').toBe(saved);
},desktop));

test('K4 does not arm on a deep link or Latest reply focus',()=>withChat(browser,async(page,server)=>{
  const q=server.fake.inject('demo','Keyboard question target',{kind:'question'}), id=server.fake.ask(q.body,true,{channel:'demo',post_id:q.id});
  const root=server.fake.inject('demo','Long thread');let last;
  for(let i=0;i<35;i++) last=server.fake.inject('demo',`Peer reply ${i}`,{thread:root.id});
  await watchKeys(page);await page.goto(`${server.origin}/#d=${id}`);await dom(page,'#posts [data-focus=true]:focus');
  const linked=await waitForPost(page,q.id);await key(page,'ArrowUp',false);await key(page,'Enter',false);expect(await focused(linked)).toBe(true);
  await openThread(page,root.id);const log=logOf(page,'thread'), end=await waitForPost(page,last.id,'replies');
  await log.evaluate(n=>n.scrollTop=0);await page.getByRole('button',{name:'Latest reply'}).press('Enter');expect(await focused(end)).toBe(true);
  await key(page,'ArrowUp',false);await key(page,'Enter',false);expect(await actionsOf(page).isVisible()).toBe(false);
},desktop));

test('K4 uses only existing read-only Copy and returns to the invoking row after denial and retry',()=>withChat(browser,async(page,server)=>{
  await watchKeys(page);await openChannel(page,server);await page.getByText('Behind the scenes · #demo',{exact:true}).click();
  await row(page,'demo/lead+demo/worker').click();const article=page.locator('#posts .msg',{hasText:'The read-only example.'});
  await article.waitFor();await enterLog(page,logOf(page,'channel'),article);await key(page,'Enter',true);
  const menu=actionsOf(page);expect(await menu.getByRole('button').allTextContents()).toEqual(['Copy text','Close']);
  await page.evaluate(()=>Object.defineProperty(navigator.clipboard,'writeText',{value:async body=>{if(!window.copied) {window.copied=body;throw new Error('Denied');}}}));
  await page.keyboard.press('Enter');await menu.getByText("Couldn't copy text.").waitFor();expect(await menu.isVisible()).toBe(true);
  await page.keyboard.press('Enter');await menu.waitFor({state:'hidden'});expect(await focused(article)).toBe(true);
  expect(await page.evaluate(()=>window.copied)).toBe('The read-only example.');expect(sent(server)).toEqual([]);
},desktop));

test('K4 does not bind coarse-primary logs',()=>withChat(browser,async(page,server)=>{
  await watchKeys(page);await openChannel(page,server);const log=logOf(page,'channel');await log.focus();await key(page,'Enter',false);
  expect(await focused(log)).toBe(true);expect(await log.getAttribute('aria-describedby')).toBeNull();
},{viewport:{width:412,height:915},isMobile:true,hasTouch:true}));

const editCalls=server=>server.frames.filter(f=>f.method==='channel.edit').map(f=>f.params);
async function selectFrom(page,input,article) {
  await input.focus();await key(page,'ArrowUp',true);
  expect(await focused(article)).toBe(true);expect(await page.locator('.edit-post').count()).toBe(0);
}
async function editFrom(page,input,article,body) {
  await selectFrom(page,input,article);await key(page,'e',true);
  const field=article.getByRole('textbox',{name:'Edit message'});
  expect(await page.locator('.edit-post').count()).toBe(1);
  expect(await field.inputValue()).toBe(body);expect(await focused(field)).toBe(true);
  expect(await input.inputValue()).toBe('');return field;
}
const noEdit=async(page,input)=>{
  await input.focus();await key(page,'ArrowUp',false);expect(await page.locator('.edit-post').count()).toBe(0);
};

test('composer Up keeps the draft focused after an Origin refusal',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject('demo','Cached message',{author:'owner'});
  await watchKeys(page);await openChannel(page,server);const article=await waitForPost(page,post.id), input=draft(page);
  server.control.refusal='origin';server.disconnect();
  await dom(page,'#app[data-pane="channel"][data-phase="origin"]');
  expect(await input.isEditable()).toBe(true);expect(await article.isVisible()).toBe(true);
  await input.focus();await page.keyboard.press('ArrowUp');
  expect(await page.evaluate(()=>window.lastKey)).toEqual(['ArrowUp',false,false]);
  expect(await focused(input)).toBe(true);
},desktop));

test.each(['channel','thread'])('composer browse exits like log browse when the %s becomes read-only',pane=>withChat(browser,async(page,server)=>{
  let writable=true;
  await page.routeWebSocket('**/ws',client=>{
    const upstream=client.connectToServer();
    upstream.onMessage(raw=>{
      const f=JSON.parse(String(raw)), room=f.result?.channels?.find(c=>c.id==='demo');
      if(room) room.writable=writable;
      client.send(JSON.stringify(f));
    });
  });
  const inThread=pane==='thread', root=inThread?server.fake.inject('demo','Thread root'):undefined;
  const post=server.fake.inject('demo','Latest owner message',{author:'owner',thread:root?.id??null});
  await watchKeys(page);await openChannel(page,server);if(root) await openThread(page,root.id);
  const article=await waitForPost(page,post.id,inThread?'replies':'posts'), input=draft(page,pane), log=logOf(page,pane);
  await selectFrom(page,input,article);
  writable=false;server.fake.inject('demo/lead+owner','Refresh conversation list',{woke:['owner']});
  await dom(page,`#${pane}-readonly:not([hidden])`);
  expect(await input.isVisible()).toBe(false);expect(await focused(article)).toBe(true);
  await page.keyboard.press('ArrowDown');
  expect.soft(await page.evaluate(()=>window.lastKey)).toEqual(['ArrowDown',false,false]);
  expect(await focused(article)).toBe(true);
  await key(page,'Escape',true);expect(await focused(log)).toBe(true);
  if(inThread) {await key(page,'Escape',true);await ready(page,'channel');}
},desktop));

test.each(['demo','demo/lead+owner'])('composer browse selects peer and owner rows in the correct log in %s',channel=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject(channel,'Owner root',{author:'owner'}), peer=server.fake.inject(channel,'Later peer root');
  await watchKeys(page);await openChannel(page,server,channel);await waitForPost(page,peer.id);
  const main=draft(page), reply=draft(page,'thread'), owner=await waitForPost(page,root.id);
  const peerRow=await waitForPost(page,peer.id);
  await selectFrom(page,main,peerRow);await key(page,'e',false);expect(await focused(peerRow)).toBe(true);
  await key(page,'ArrowUp',true);expect(await focused(owner)).toBe(true);
  server.fake.reactAs(root.id,'👍','demo/lead');await owner.getByRole('button',{name:'Thumbs up, 1'}).waitFor();
  expect(await focused(owner)).toBe(true);await key(page,'Enter',true);await page.keyboard.press('Escape');await actionsOf(page).waitFor({state:'hidden'});expect(await focused(owner)).toBe(true);
  await page.keyboard.press('Shift+E');expect(await owner.getByLabel('Edit message').count()).toBe(1);
  expect(await owner.getByLabel('Edit message').inputValue()).toBe(root.body);
  await owner.getByRole('button',{name:'Cancel'}).click();expect(await focused(main)).toBe(true);
  await selectFrom(page,main,peerRow);await key(page,'ArrowDown',true);expect(await focused(main)).toBe(true);
  const own=server.fake.inject(channel,'Owner reply',{author:'owner',thread:root.id});await openThread(page,root.id);
  const inThread=await waitForPost(page,own.id,'replies');expect(await page.locator(postSelector(own.id)).count()).toBe(0);
  await selectFrom(page,reply,inThread);await key(page,'Escape',true);expect(await focused(reply)).toBe(true);
  await selectFrom(page,reply,inThread);await key(page,'ArrowDown',true);expect(await focused(reply)).toBe(true);
  await selectFrom(page,main,peerRow);await key(page,'Escape',true);expect(await focused(main)).toBe(true);
  const edit=await editFrom(page,reply,inThread,own.body);await main.focus();await key(page,'ArrowUp',false);await edit.fill('Revised reply');
  await inThread.getByRole('button',{name:'Save'}).click();await inThread.getByText('Revised reply',{exact:true}).waitFor();
  expect(await focused(reply)).toBe(true);expect(editCalls(server)).toEqual([{post:own.id,body:'Revised reply'}]);expect(sent(server)).toEqual([]);
},desktop));

test('composer Up selects the newest intersecting row, not the newest loaded row',()=>withChat(browser,async(page,server)=>{
  await watchKeys(page);await openChannel(page,server);const main=draft(page), log=logOf(page,'channel');
  await main.focus();await log.evaluate(n=>{n.scrollTop=n.scrollHeight/2;});await frame(page);
  const id=await log.evaluate(n=>{
    const box=n.getBoundingClientRect();return [...n.querySelectorAll('article[data-post-id]')].filter(row=>{
      const rect=row.getBoundingClientRect();return rect.top<box.bottom&&rect.bottom>box.top;
    }).at(-1)?.dataset.postId;
  });
  expect(id).toBeTruthy();expect(id).not.toBe(await log.locator('article[data-post-id]').last().getAttribute('data-post-id'));
  await selectFrom(page,main,page.locator(postSelector(id)));await key(page,'Escape',true);expect(await focused(main)).toBe(true);
},desktop));

test('E from log browse returns to the same live row; reserved E keys do not edit',()=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo','Editable from log',{author:'owner'});
  await watchKeys(page);await openChannel(page,server);const article=await waitForPost(page,own.id),log=logOf(page,'channel');
  await enterLog(page,log,article);
  for(const flags of [{ctrlKey:true},{altKey:true},{metaKey:true},{repeat:true},{isComposing:true},{keyCode:229}]) {
    expect(await article.evaluate((n,flags)=>n.dispatchEvent(new KeyboardEvent('keydown',{key:'e',bubbles:true,cancelable:true,...flags})),flags)).toBe(true);
    expect(await page.locator('.edit-post').count()).toBe(0);
  }
  await key(page,'e',true);expect(await article.getByLabel('Edit message').count()).toBe(1);
  await article.getByRole('button',{name:'Cancel'}).click();expect(await focused(article)).toBe(true);
  await key(page,'e',true);await article.getByLabel('Edit message').fill('From log');await article.getByRole('button',{name:'Save'}).click();
  await article.getByText('From log',{exact:true}).waitFor();expect(await focused(article)).toBe(true);
  await key(page,'Escape',true);expect(await focused(log)).toBe(true);
},desktop));

test.each([['removed',{removed:true}],['legacy',{legacy:true}],['decision',{decision:{decision_id:'d1',step:'requested'}}]])('E does not edit a browsed %s owner post',(_label,fields)=>withChat(browser,async(page,server)=>{
  server.fake.inject('demo','Older editable owner post',{author:'owner'});
  const last=server.fake.inject('demo','Latest owner post',{author:'owner',...fields});
  await watchKeys(page);await openChannel(page,server);const lastRow=await waitForPost(page,last.id);await selectFrom(page,draft(page),lastRow);await key(page,'e',false);expect(await focused(lastRow)).toBe(true);
  expect(server.frames.filter(f=>f.method==='channel.history'&&f.params.before)).toEqual([]);expect(editCalls(server)).toEqual([]);
},desktop));

test('composer browse leaves draft navigation, reserved keys, and popups alone',()=>withChat(browser,async(page,server)=>{
  const file=server.fake.inject('demo','',{author:'owner',attachments:['/fixture/file.txt']});
  await watchKeys(page);await openChannel(page,server);const main=draft(page), own=await waitForPost(page,file.id);
  await main.fill(' ');await noEdit(page,main);
  await main.fill('abc\ndef');await main.evaluate(n=>n.setSelectionRange(6,6));await noEdit(page,main);
  expect(await main.evaluate(n=>[n.value,n.selectionStart,n.selectionEnd])).toEqual(['abc\ndef',2,2]);
  await main.evaluate(n=>n.setSelectionRange(1,6));await noEdit(page,main);await main.fill('');
  for(const chord of ['Shift+ArrowUp','Control+ArrowUp','Meta+ArrowUp']) await key(page,chord,false);
  for(const flags of [{isComposing:true},{keyCode:229},{modifierAltGraph:true}]) expect(await main.evaluate((n,flags)=>
    n.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowUp',bubbles:true,cancelable:true,...flags})),flags)).toBe(true);
  await main.evaluate(n=>n.addEventListener('keydown',e=>e.preventDefault(),{capture:true,once:true}));await key(page,'ArrowUp',true);
  expect(await page.locator('.edit-post').count()).toBe(0);
  await page.locator('#open-picker').click();await page.keyboard.press('ArrowUp');expect(await picker(page).isVisible()).toBe(true);
  expect(await page.locator('.edit-post').count()).toBe(0);await close(page);
  await page.locator('#channel-form .attach-plus').click();await noEdit(page,main);
  await key(page,'Escape',true);await main.fill('@');await page.locator('#channel-mentions').waitFor();await key(page,'ArrowUp',true);
  expect(await page.locator('.edit-post').count()).toBe(0);await main.fill('');
  await main.fill('hold');await page.keyboard.down('ArrowUp');await main.fill('');await page.keyboard.down('ArrowUp');await page.keyboard.up('ArrowUp');
  expect(await page.evaluate(()=>window.lastKey)).toEqual(['ArrowUp',false,true]);
  await editFrom(page,main,own,'');await own.getByRole('button',{name:'Cancel'}).click();expect(sent(server)).toEqual([]);
},desktop));

test('composer browse blocks a local placeholder only in lists showing it, and allows browsing the sole thread root',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Owner root',{author:'owner'}), reply=draft(page,'thread'), main=draft(page);
  await page.addInitScript(()=>localStorage.setItem('atm-chat-outbox-1',JSON.stringify([['demo','unsettled','Parked root',null,null,null,null,true]])));
  await watchKeys(page);await page.goto(`${server.origin}/#c=demo&t=${root.id}`);await ready(page,'thread');await dom(page,'#posts .outbox');
  await noEdit(page,main);await page.getByText('No replies yet.',{exact:true}).waitFor();await selectFrom(page,reply,await waitForPost(page,root.id,'replies'));await key(page,'Escape',true);
  const own=server.fake.inject('demo','Own reply',{thread:root.id,author:'owner'}), article=await waitForPost(page,own.id,'replies');
  await editFrom(page,reply,article,own.body);await article.getByRole('button',{name:'Cancel'}).click();expect(editCalls(server)).toEqual([]);
},desktop));

test('E leaves a busy post alone and does not restore focus after navigating away',()=>withChat(browser,async(page,server)=>{
  server.fake.inject('demo','Older editable message',{author:'owner'});
  const own=server.fake.inject('demo','Busy owner post',{author:'owner'}), held=Promise.withResolvers();
  await page.routeWebSocket('**/ws',client=>{const upstream=client.connectToServer();upstream.onMessage(raw=>client.send(raw));
    client.onMessage(raw=>{if(JSON.parse(raw).method==='channel.edit') held.resolve(()=>upstream.send(raw));else upstream.send(raw);});});
  await watchKeys(page);await openChannel(page,server);const main=draft(page), article=await waitForPost(page,own.id);
  const field=await editFrom(page,main,article,own.body);await field.fill('Updated');await article.getByRole('button',{name:'Save'}).click();
  const release=await held.promise;await selectFrom(page,main,article);await key(page,'e',false);
  await row(page,'demo/lead+owner').click();await page.locator('#channel-log').focus();release();
  const fence=server.fake.inject('demo/lead+owner','New view frame');await waitForPost(page,fence.id);
  expect(await focused(page.locator('#channel-log'))).toBe(true);expect(sent(server)).toEqual([]);
},desktop));

test.each(['channel','thread'])('browse edit Cancel refocuses the %s composer offline without enabling Save',(pane)=>withChat(browser,async(page,server)=>{
  let canEdit=true;
  await page.routeWebSocket('**/ws',client=>{const upstream=client.connectToServer();upstream.onMessage(raw=>{
    const f=JSON.parse(raw);if(!canEdit&&f.type==='connected') f.methods=f.methods.filter(m=>m!=='channel.edit');client.send(JSON.stringify(f));
  });});
  const root=pane==='thread'?server.fake.inject('demo','Parent post'):undefined, list=root?'replies':'posts';
  const own=server.fake.inject('demo','Writable now',{author:'owner',thread:root?.id??null});
  await watchKeys(page);await openChannel(page,server);if(root) await openThread(page,root.id);
  const article=await waitForPost(page,own.id,list), input=draft(page,pane), field=await editFrom(page,input,article,own.body);
  await field.fill('Do not send');await page.context().setOffline(true);await dom(page,'#app[data-phase=offline]');
  expect(await article.getByRole('button',{name:'Save'}).isDisabled()).toBe(true);expect(await field.inputValue()).toBe('Do not send');
  expect(await input.isEditable()).toBe(true);
  await article.getByRole('button',{name:'Cancel'}).click();
  expect(await focused(input),'Cancel returns to the invoking textarea before any other focus action').toBe(true);
  await selectFrom(page,input,article);await key(page,'e',false);canEdit=false;
  await page.context().setOffline(false);await ready(page,pane);await waitForPost(page,own.id,list);await selectFrom(page,input,article);await key(page,'e',false);
  expect(editCalls(server)).toEqual([]);expect(sent(server)).toEqual([]);
},desktop));

test('composer browse is inactive during attachment preparation, staging, handoff or unknown receipt',()=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo','Editable after the attachment clears',{author:'owner'}), held=Promise.withResolvers();
  await page.route('**/upload?*',r=>r.fulfill({status:201,json:{path:'/fixture/pick.jpg',size:r.request().postDataBuffer().length}}));
  await page.routeWebSocket('**/ws',client=>{const upstream=client.connectToServer();upstream.onMessage(raw=>client.send(raw));
    client.onMessage(raw=>{const f=JSON.parse(raw);if(f.method!=='channel.post') upstream.send(raw);
      else held.resolve(()=>client.send(JSON.stringify({type:'response',id:f.id,error:{code:'refused',message:'Unknown handoff'}})));});});
  await watchKeys(page);await openChannel(page,server);await waitForPost(page,own.id);const main=draft(page);
  await main.evaluate(n=>{
    const decode=window.createImageBitmap;
    window.createImageBitmap=()=>new Promise(resolve=>{window.finishDecode=()=>{window.createImageBitmap=decode;resolve(decode(document.createElement('canvas')));};});
    const clipboardData=new DataTransfer();clipboardData.items.add(new File(['pending'],'pick.png',{type:'image/png'}));
    n.dispatchEvent(new ClipboardEvent('paste',{clipboardData,bubbles:true,cancelable:true}));
  });
  await noEdit(page,main);await page.evaluate(()=>window.finishDecode());await dom(page,'#channel-form .picks canvas');await noEdit(page,main);
  await page.locator('#channel-form button[type=submit]').click();const uncertain=await held.promise;
  expect(await main.getAttribute('readonly')).not.toBeNull();await noEdit(page,main);
  uncertain();await dom(page,'#channel-form [data-retry]');await noEdit(page,main);expect(editCalls(server)).toEqual([]);
},desktop));

test('composer browse does not fetch older history or activate in a read-only conversation',()=>withChat(browser,async(page,server)=>{
  const back='demo/lead+demo/worker', own=server.fake.inject(back,'Read-only owner post',{author:'owner'});
  await watchKeys(page);await openChannel(page,server);await page.locator('#older').waitFor();await draft(page).focus();await key(page,'ArrowUp',true);await key(page,'Escape',true);
  await page.getByText('Behind the scenes · #demo',{exact:true}).click();await row(page,back).click();await waitForPost(page,own.id);
  expect(await draft(page).isVisible()).toBe(false);await page.locator('#channel-log').focus();await key(page,'ArrowUp',false);
  expect(await page.locator('.edit-post').count()).toBe(0);expect(editCalls(server)).toEqual([]);
  expect(server.frames.filter(f=>f.method==='channel.history'&&f.params.before)).toEqual([]);
},desktop));

test('composer browse is inactive on coarse primary even with a focused writable field',()=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo','Owner post',{author:'owner'});await watchKeys(page);await openChannel(page,server);await waitForPost(page,own.id);
  await noEdit(page,draft(page));expect(sent(server)).toEqual([]);
},{viewport:{width:412,height:915},isMobile:true,hasTouch:true}));

test('K1 opens the same picker once and restores the draft caret',()=>withChat(browser,async(page,server)=>{
  await platform(page,'Linux x86_64');server.fake.directory();
  const root=server.fake.inject('demo','Fixture thread for the reply draft');
  server.fake.inject('demo','Seed reply to expose the thread link',{thread:root.id});
  await page.goto(server.origin);await ready(page);
  const project=row(page,'demo'), button=launcher(page);
  await button.click();const matches=await tutorMatches(page);
  expect(matches).toHaveLength(2);expect(directoryCalls(server)).toBe(1);
  await close(page);expect(await focused(button)).toBe(true);

  await native(page,project,'Meta+k');await pressOpen(page,project,'Control+k');
  expect(await button.getAttribute('aria-keyshortcuts')).toBe('Control+K');
  expect(await button.getAttribute('title')).toContain('Ctrl+K');
  expect(await tutorMatches(page)).toEqual(matches);expect(directoryCalls(server)).toBe(2);
  await close(page);expect(await focused(project)).toBe(true);
  await project.click();await ready(page,'channel');
  const input=draft(page);
  // Wait for the separate initial activity sample, via its directory-only mention.
  await input.fill('@quiet/seat-96');await page.getByRole('option',{name:'@quiet/seat-96',exact:true}).waitFor();
  await input.fill('Leave this draft unsent');await input.evaluate(node=>node.setSelectionRange(6,10));
  const before=directoryCalls(server);
  await pressOpen(page,input,'Control+k');
  expect(await tutorMatches(page)).toEqual(matches);expect(directoryCalls(server)).toBe(before+1);
  await search(page).press('ArrowDown');
  const selected=await search(page).getAttribute('aria-activedescendant');
  expect(await firstContact(page).getAttribute('aria-selected')).toBe('true');
  await pressOpen(page,page.locator('#picker-cancel'),'Control+k');
  expect(await search(page).inputValue()).toBe('tutor');
  expect(await search(page).getAttribute('aria-activedescendant')).toBe(selected);
  expect(await firstContact(page).getAttribute('aria-selected')).toBe('true');
  expect(directoryCalls(server)).toBe(before+1);
  await close(page);expect(await focused(input)).toBe(true);
  expect(await input.evaluate(node=>[node.value,node.selectionStart,node.selectionEnd])).toEqual(['Leave this draft unsent',6,10]);

  const oldRow=row(page,'demo/lead+owner'), old=await oldRow.elementHandle();
  await pressOpen(page,oldRow,'Control+k');
  server.fake.inject('demo/lead+owner','Replace the invoking row',{author:'demo/lead',woke:['owner']});
  await page.waitForFunction(node=>!node.isConnected,old);
  await close(page);expect(await focused(button)).toBe(true);

  await openThread(page,root.id);
  const reply=draft(page,'thread');await reply.fill('Leave this reply too');
  await pressOpen(page,reply,'Control+k');await close(page);
  expect(await focused(reply)).toBe(true);expect(await reply.inputValue()).toBe('Leave this reply too');
  await pressOpen(page,reply,'Control+k');
  await search(page).fill('demo/chief');
  await picker(page).getByRole('option',{name:/demo\/chief.*Open DM/i}).click();
  await ready(page,'channel');expect(await page.locator('#channel-title').textContent()).toContain('demo chief');
  expect(sent(server)).toEqual([]);

  await pressOpen(page,input,'Control+k');await tutorMatches(page);await firstContact(page).click();
  await page.getByText(`To: ${recipient}`,{exact:true}).waitFor();
  expect(await row(page,newRow).count()).toBe(0);expect(sent(server)).toEqual([]);
  await input.fill('Written only after selecting');await page.locator('#channel-form button[type=submit]').click();
  await page.locator('#posts [data-post-id]',{hasText:'Written only after selecting'}).waitFor();
  expect(await row(page,newRow).count()).toBe(1);
  expect(sent(server).map(f=>[f.method,f.params.to])).toEqual([['channel.post',recipient]]);
},desktop));

test('K1 leaves reserved targets and touch alone',async()=>{
  await withChat(browser,async(page,server)=>{
    const cdp=await platform(page,'MacIntel');
    const post=server.fake.inject('demo','Inline edit control',{author:'owner'});
    await openChannel(page,server);const input=draft(page), log=page.locator('#channel-log');
    for(const keys of ['Control+k','Meta+Shift+k','Meta+Alt+k','Meta+Control+k']) await native(page,log,keys);
    await log.focus();await page.keyboard.down('k');await page.keyboard.down('Meta');await page.keyboard.down('k');
    await page.keyboard.up('k');await page.keyboard.up('Meta');
    expect(await lastK(page)).toEqual({trusted:true,repeat:true,prevented:false});expect(await picker(page).isVisible()).toBe(false);
    for(const flags of [{isComposing:true},{keyCode:229},{modifierAltGraph:true}]) {
      const result=await log.evaluate((node,flags)=>{
        const e=new KeyboardEvent('keydown',{key:'k',metaKey:true,bubbles:true,cancelable:true,...flags});
        return {flags:[e.isComposing,e.keyCode,e.getModifierState('AltGraph')],native:node.dispatchEvent(e)};
      },flags);
      expect(result).toEqual({flags:[flags.isComposing??false,flags.keyCode??0,flags.modifierAltGraph??false],native:true});
      expect(await picker(page).isVisible()).toBe(false);
    }
    await log.evaluate(node=>node.addEventListener('keydown',function handled(e){
      if(e.key==='k') {e.preventDefault();node.removeEventListener('keydown',handled);}
    }));
    await log.press('Meta+k');expect(await lastK(page)).toMatchObject({prevented:true});expect(await picker(page).isVisible()).toBe(false);

    await input.fill('@');const mentions=page.locator('#channel-form .mention-picks');await mentions.waitFor();
    await native(page,input,'Meta+k');expect(await mentions.isVisible()).toBe(true);
    await input.press('Escape');expect(await mentions.isVisible()).toBe(false);
    const attach=page.locator('#channel-form .attach-plus'), choices=page.locator('#channel-form .attach-choices');
    await attach.click();await choices.waitFor();
    await native(page,choices.getByRole('button',{name:'Files'}),'Meta+k');await native(page,input,'Meta+k');
    expect(await choices.isVisible()).toBe(true);await attach.press('Escape');expect(await choices.isVisible()).toBe(false);

    const article=await waitForPost(page,post.id), actions=page.locator('#message-actions');
    await article.getByRole('button',{name:'Message actions'}).press('Enter');await actions.waitFor();
    const edit=actions.getByRole('button',{name:'Edit',exact:true});await native(page,edit,'Meta+k');
    expect(await actions.isVisible()).toBe(true);await edit.click();
    const editor=article.getByRole('textbox',{name:'Edit message'});await editor.waitFor();
    // Other controls remain native even when focus leaves the active inline edit.
    await native(page,editor,'Meta+k');await native(page,input,'Meta+k');
    await article.getByRole('button',{name:'Cancel',exact:true}).click();
    await page.evaluate(()=>{
      const input=document.createElement('input');input.id='fixture-input';document.querySelector('#app').append(input);
      const editor=document.createElement('div');editor.contentEditable='true';editor.id='fixture-editable';document.querySelector('#app').append(editor);
      const outside=document.createElement('button');outside.id='outside';document.body.append(outside);
    });
    for(const id of ['fixture-input','fixture-editable','outside']) await native(page,page.locator(`#${id}`),'Meta+k');
    await pressOpen(page,input,'Meta+k');
    expect(await launcher(page).getAttribute('aria-keyshortcuts')).toBe('Meta+K');
    expect(await launcher(page).getAttribute('title')).toContain('⌘K');await close(page);
    await cdp.send('Emulation.setTouchEmulationEnabled',{enabled:true,maxTouchPoints:1});
    await dom(page,'#open-picker:not([aria-keyshortcuts]):not([title])');await native(page,input,'Meta+k');
    await cdp.send('Emulation.setTouchEmulationEnabled',{enabled:false});
    await dom(page,'#open-picker[aria-keyshortcuts="Meta+K"]');
    await page.goBack();await ready(page);await page.locator('#open-settings').click();await ready(page,'settings');
    await native(page,page.locator('#settings-back'),'Meta+k');expect(sent(server)).toEqual([]);
    expect(await page.evaluate(()=>{
      window.dispatchEvent(new PageTransitionEvent('pagehide'));
      return document.onkeydown===null;
    })).toBe(true);
  },desktop);
  for(const phase of ['identity','origin']) await withChat(browser,async(page,server)=>{
    await platform(page,'MacIntel');server.control.refusal=phase;
    await page.goto(server.origin);await dom(page,`#app[data-phase="${phase}"]`);
    expect(await launcher(page).isVisible()).toBe(false);
    await native(page,page.locator('#channel-log'),'Meta+k');
  },desktop);
  await withChat(browser,async(page,server)=>{
    await platform(page,'Linux x86_64');await page.goto(server.origin);await ready(page);
    expect(await page.evaluate(()=>matchMedia('(pointer:coarse)').matches)).toBe(true);
    await native(page,launcher(page),'Control+k');
    expect(await launcher(page).getAttribute('aria-keyshortcuts')).toBeNull();expect(await launcher(page).getAttribute('title')).toBeNull();
    await launcher(page).tap();await picker(page).waitFor();await close(page);
    expect(await focused(launcher(page))).toBe(true);
  },{viewport:{width:412,height:915},isMobile:true,hasTouch:true});
});
