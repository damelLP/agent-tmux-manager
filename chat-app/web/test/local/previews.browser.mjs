import { join } from 'node:path';
import { afterAll, beforeAll, expect, it } from 'vitest';
import { dom, frame, launch, openChannel, postSelector, waitForPost, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>browser?.close());
const first='https://example.test/story?q=one&next=two#part', second='https://example.test/next', third='https://else.test/third';
const canonical=first.split('#')[0];
const viewport=width=>({viewport:{width,height:850},hasTouch:width===390,isMobile:width===390});
const card=(url,title='A read worth sharing',description='A short description from the source page.')=>({url,title,site:'Example News',description,fetched_at:1700000000});
const isPreview=url=>url.pathname==='/preview';
const response=(page,method)=>page.waitForResponse(r=>isPreview(new URL(r.url()))&&r.request().method()===method,{timeout:0});
const composer=page=>page.locator('#channel-form');
const actions=page=>page.getByRole('dialog',{name:'Message actions'});
const bodyRow=(page,body)=>page.locator('article[data-post-id]').filter({has:page.locator('.body').getByText(body,{exact:true})});
const removePreview=box=>box.getByRole('button',{name:'Remove preview',exact:true});

function previewFake(server,{disabled=false,outcome,holdRead}={}) {
  const cards=new Map(), calls=[], ready=Promise.withResolvers();
  server.control.http=(req,res)=>{
    const url=new URL(req.url,server.origin);
    if(!isPreview(url)) return false;
    const json=(status,data)=>res.writeHead(status,{'Content-Type':'application/json','Cache-Control':'no-store','X-Content-Type-Options':'nosniff'}).end(JSON.stringify(data));
    if(disabled){calls.push({method:req.method});json(404,{error:'disabled'});return true;}
    if(req.method==='GET') {
      const ids=url.searchParams.get('posts').split(',').filter(Boolean);
      calls.push({method:'GET',ids});
      const found=Object.fromEntries(ids.filter(id=>cards.has(id)).map(id=>[id,cards.get(id)]));
      if(holdRead) void holdRead.then(()=>json(200,{posts:found}));else json(200,{posts:found});
    } else if(req.method==='DELETE') {
      const id=url.searchParams.get('post'), link=url.searchParams.get('u');
      calls.push({method:'DELETE',id,link,origin:req.headers.origin});
      if(link.includes('#')) {json(400,{error:'invalid_params'});return true;}
      cards.set(id,(cards.get(id)??[]).filter(c=>c.url!==link));
      res.writeHead(204).end();
    } else if(req.method==='POST') {
      let text='';req.setEncoding('utf8');req.on('data',s=>text+=s);
      req.on('end',async()=>{
        const {post,urls}=JSON.parse(text);
        calls.push({method:'POST',post,urls,origin:req.headers.origin});ready.resolve(post);
        const result=outcome?await outcome:{status:200};
        const allowed=urls.filter(url=>!url.includes('#'));
        const next=result.cards?result.cards.filter(c=>allowed.includes(c.url)):allowed.map(url=>(cards.get(post)??[]).find(c=>c.url===url)??card(url,url===second?'A new page':'A read worth sharing'));
        if(result.status===200) cards.set(post,next);
        json(result.status,result.status===200?{cards:next}:{error:'storage'});
      });
    } else {json(405,{error:'invalid_params'});}
    return true;
  };
  return {cards,calls,requested:ready.promise};
}
async function send(page,text) {
  const form=composer(page);await form.locator('textarea').fill(text);await form.locator('button[type=submit]').click();
}
async function phoneHold(page,row) {
  // Drive the existing 500 ms hold along the page's clock, not elapsed time.
  const target=row.locator('.body');await target.scrollIntoViewIfNeeded();await frame(page);
  const b=await target.boundingBox(), client=await page.context().newCDPSession(page);
  const time=Date.now();await page.clock.install({time});await page.clock.pauseAt(time+60_000);
  await client.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:[{x:b.x+b.width-8,y:b.y+b.height/2}]});
  await page.clock.runFor(500);
  await client.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});await page.clock.resume();
}
const shot=async(page,name)=>{
  if(process.env.ATM_CHAT_TEST_SHOTS) await page.screenshot({path:join(process.env.ATM_CHAT_TEST_SHOTS,`previews-${name}.png`)});
};

it('requests at most three distinct links once after a committed owner send, never for an agent',()=>withChat(browser,async(page,server)=>{
  const preview=previewFake(server), blocked=Promise.withResolvers();
  await page.routeWebSocket('**/ws',client=>{
    const upstream=client.connectToServer();
    client.onMessage(raw=>{
      if(JSON.parse(String(raw)).method==='channel.post') blocked.resolve(()=>upstream.send(raw));
      else upstream.send(raw);
    });
  });
  await openChannel(page,server);
  const writing=response(page,'POST');
  await send(page,`[First](${first}) ${first} ${second} (${third}). https://example.test/fourth`);
  const release=await blocked.promise;
  expect(preview.calls.filter(c=>c.method==='POST')).toEqual([]);
  release();
  expect((await writing).status()).toBe(200);
  const id=await preview.requested, row=await waitForPost(page,id);
  await row.getByRole('link',{name:'A new page'}).waitFor();
  expect(await row.locator('.preview a').first().getAttribute('href')).toBe(canonical);
  expect(await row.locator('.body a').first().getAttribute('href')).toBe(first);
  const peer=server.fake.inject('demo','Agent link https://example.test/agent');
  await waitForPost(page,peer.id);await frame(page);
  expect(preview.calls.filter(c=>c.method==='POST')).toEqual([{method:'POST',post:id,urls:[canonical,second,third],origin:server.origin}]);
  expect(await page.locator(postSelector(peer.id)).getByRole('link').allTextContents()).toEqual(['https://example.test/agent']);
}));

it('reads history without fetching pages and renders only matching cards as literal text',()=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo',`Reader link ${first}`,{author:'owner',attachments:['/fixture/note.txt']});
  const peer=server.fake.inject('demo',`Agent link ${first}`);
  const preview=previewFake(server), literal='<img onerror>', site='<b>Example</b>', description='<i>Plain description</i>';
  preview.cards.set(own.id,[{...card(canonical,literal,description),site},card('https://unrelated.test/','Unrelated href')]);
  preview.cards.set(peer.id,[card(canonical,'Not an owner preview')]);
  const reading=response(page,'GET');await openChannel(page,server);
  const row=await waitForPost(page,own.id);expect((await reading).status()).toBe(200);
  const title=row.getByRole('link',{name:literal,exact:true});await title.waitFor();
  expect(await title.evaluate(a=>[a.textContent,a.href,a.target,a.rel])).toEqual([literal,canonical,'_blank','noopener noreferrer']);
  expect(await row.locator('.preview img, .preview b, .preview i').count()).toBe(0);
  expect(await row.locator('.preview small').textContent()).toBe(site);
  expect(await row.locator('.preview p').textContent()).toBe(description);
  expect(await row.locator('.body + .previews + .files').count()).toBe(1);
  expect(await row.locator('.preview a').allTextContents()).toEqual([literal]);
  expect(await page.locator(postSelector(peer.id)).locator('.preview').count()).toBe(0);
  expect(preview.calls.every(c=>c.method==='GET'&&c.ids.length<=50)).toBe(true);
  expect(preview.calls.some(c=>c.ids.includes(own.id))).toBe(true);
}));

it.each([{status:502},{status:200,cards:[]}])('leaves the plain message when a held preview returns $status with no card',result=>withChat(browser,async(page,server)=>{
  const gate=Promise.withResolvers(), preview=previewFake(server,{outcome:gate.promise});
  const read=response(page,'GET');await openChannel(page,server);await read;
  const done=response(page,'POST');await send(page,first);
  const row=await waitForPost(page,await preview.requested), waiting=row.getByText('Fetching preview…',{exact:true});
  await frame(page);expect(await waiting.count()).toBe(0);
  gate.resolve(result);expect((await done).status()).toBe(result.status);await frame(page);
  expect(await row.getByRole('link').allTextContents()).toEqual([first]);
  expect(await row.locator('.preview,.ask-state').count()).toBe(0);
}));

it('keeps a disabled bridge silent on read and send',()=>withChat(browser,async(page,server)=>{
  const preview=previewFake(server,{disabled:true});
  await page.addInitScript(()=>{
    window.previewWaited=false;
    new MutationObserver(()=>{window.previewWaited ||= !!document.querySelector('.preview-wait');}).observe(document,{childList:true,subtree:true});
  });
  const read=response(page,'GET');await openChannel(page,server);expect((await read).status()).toBe(404);await frame(page);
  await send(page,first);const row=bodyRow(page,first);await row.waitFor();await frame(page);
  expect(await row.getByRole('link').allTextContents()).toEqual([first]);
  expect(await row.locator('.preview,.ask-state').count()).toBe(0);
  expect(await page.evaluate(()=>window.previewWaited)).toBe(false);
  expect(preview.calls.every(c=>c.method==='GET')).toBe(true);
}));

it('does not show a waiting line when a send is confirmed before the disabled bridge answers',()=>withChat(browser,async(page,server)=>{
  const post=Promise.withResolvers(), release=Promise.withResolvers();
  await page.route('**/preview*',async route=>{
    if(route.request().method()==='POST') post.resolve(route.request().postDataJSON().post);
    await release.promise;await route.fulfill({status:404,body:'{}'});
  });
  try {
    const reading=page.waitForRequest(r=>isPreview(new URL(r.url()))&&r.method()==='GET');
    await openChannel(page,server);await reading;
    await send(page,first);const row=await waitForPost(page,await post.promise);await frame(page);
    const waiting=await row.getByText('Fetching preview…',{exact:true}).count();
    const done=response(page,'POST');release.resolve();await done;expect(waiting).toBe(0);
  } finally {release.resolve();}
}));

it('does not offer either preview removal control when the owner loses permission',()=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo',second,{author:'owner'}), preview=previewFake(server);
  preview.cards.set(own.id,[card(second)]);
  await page.addInitScript(()=>{
    const saved=window.fetch;window.previewDeletes=0;
    window.fetch=(...args)=>{if(args[1]?.method==='DELETE') window.previewDeletes++;return saved(...args);};
  });
  await openChannel(page,server);const row=await waitForPost(page,own.id);
  const old=await removePreview(row).elementHandle();
  await page.evaluate(()=>{Object.defineProperty(navigator,'onLine',{value:false,configurable:true});dispatchEvent(new Event('offline'));});
  await dom(page,'#app[data-phase=offline]');await frame(page);
  expect(await row.locator('.preview a').count()).toBe(1);
  expect(await removePreview(row).count()).toBe(0);
  await row.getByRole('button',{name:'Message actions'}).press('Enter');
  expect(await actions(page).isVisible()).toBe(true);expect(await removePreview(actions(page)).count()).toBe(0);
  // Invoke the old control after a render: its handler must recheck the current permission.
  expect(await old.evaluate(button=>{button.click();return window.previewDeletes;})).toBe(0);
},viewport(1280)));

it.each([390,1280])('shows fitted cards at %i px and keeps the log at the bottom as they arrive',width=>withChat(browser,async(page,server)=>{
  const gate=Promise.withResolvers(), preview=previewFake(server,{outcome:gate.promise});
  const reading=response(page,'GET');await openChannel(page,server);await reading;
  await send(page,`Worth a read: ${first}\nAnd a second source: ${second}`);
  const id=await preview.requested, row=await waitForPost(page,id);
  const bottom=page.locator('#channel-log').evaluate(el=>{
    el.scrollTop=el.scrollHeight;return el.scrollHeight>el.clientHeight;
  });
  expect(await bottom).toBe(true);await frame(page);
  gate.resolve({status:200,cards:[card(canonical,'The first source: a short guide to making room for links',
    'A preview can show you what you will read before you leave the conversation. Long words should wrap, even ' + 'together'.repeat(17)),
    card(second,'The second source: a longer title that may need two lines in a narrow conversation') ]});
  await row.getByRole('link',{name:/The second source/}).waitFor();await frame(page);
  expect(await page.locator('#channel-log').evaluate(el=>el.scrollHeight-el.clientHeight-el.scrollTop)).toBeLessThanOrEqual(2);
  const sizes=await row.locator('.preview').evaluateAll(nodes=>nodes.map(el=>{
    const box=el.getBoundingClientRect(), row=el.closest('.msg').getBoundingClientRect();
    return [el.scrollWidth===el.clientWidth,box.right<=row.right,box.width<=480&&box.width>0];
  }));
  expect(sizes).toEqual([[true,true,true],[true,true,true]]);
  const box=await row.locator('.preview').first().evaluate(el=>{
    const s=getComputedStyle(el);return [s.paddingTop,s.paddingLeft,s.paddingBottom,s.rowGap,s.borderTopLeftRadius,s.marginRight];
  });
  expect(box).toEqual(['8px','12px','9px','2px','4px','0px']);
  expect(await row.locator('.preview a').first().evaluate(a=>getComputedStyle(a).textDecorationLine)).toBe('none');
  expect(await page.evaluate(()=>[document.documentElement.scrollWidth,innerWidth,matchMedia('(pointer:fine)').matches])).toEqual([width,width,width===1280]);
  await shot(page,String(width));
},viewport(width)));

it.each([1280,390])('removes a card via the %i px action and it stays removed after reload',width=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo',`Remove this preview ${first}`,{author:'owner'});
  const preview=previewFake(server);preview.cards.set(own.id,[card(canonical)]);
  await openChannel(page,server);const row=await waitForPost(page,own.id), shown=row.getByRole('link',{name:'A read worth sharing'});
  await shown.waitFor();
  const deleting=response(page,'DELETE');
  if(width===1280) await removePreview(row).click();
  else {
    expect(await removePreview(row).count()).toBe(0);
    await phoneHold(page,row);
    expect(await actions(page).isVisible()).toBe(true);
    await removePreview(actions(page)).tap();
  }
  expect((await deleting).status()).toBe(204);await shown.waitFor({state:'detached'});
  expect(await row.getByRole('link').allTextContents()).toEqual([first]);
  await page.goBack();await dom(page,'#app[data-pane=home]');
  await page.reload();
  const reading=response(page,'GET'), channel=page.locator('#app[data-phase=live] #channels [data-channel="demo"]');
  await (width===390?channel.tap():channel.click());
  expect((await reading).status()).toBe(200);await waitForPost(page,own.id);await frame(page);
  expect(await shown.count()).toBe(0);
  expect(await row.getByRole('link').allTextContents()).toEqual([first]);
  expect(preview.calls.filter(c=>c.method!=='GET')).toEqual([{method:'DELETE',id:own.id,link:canonical,origin:server.origin}]);
},viewport(width)));

it('keeps an open attachment reader in place when history adds a preview',()=>withChat(browser,async(page,server)=>{
  const file='/fixture/note.txt', text='Example attachment contents', own=server.fake.inject('demo',first,{author:'owner',attachments:[file]});
  const gate=Promise.withResolvers(), preview=previewFake(server,{holdRead:gate.promise});
  preview.cards.set(own.id,[card(canonical)]);
  const previews=server.control.http;
  server.control.http=(req,res)=>{
    if(new URL(req.url,server.origin).pathname!=='/file') return previews(req,res);
    res.writeHead(200,{'Content-Type':'text/plain; charset=utf-8','Content-Length':Buffer.byteLength(text)}).end(req.method==='HEAD'?undefined:text);
    return true;
  };
  await openChannel(page,server);
  const row=await waitForPost(page,own.id);
  await row.getByRole('button',{name:'note.txt',exact:false}).click();
  const dialog=page.getByRole('dialog',{name:'note.txt',exact:true});
  await dialog.getByText(text,{exact:true}).waitFor();
  gate.resolve();await row.locator('.preview a').waitFor({state:'attached'});
  expect(await dialog.isVisible()).toBe(true);
  expect(await dialog.getByText(text,{exact:true}).isVisible()).toBe(true);
}));

it('after a confirmed edit replaces removed links and clears the list when none remain',()=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo',`Replace ${first}`,{author:'owner'});
  const preview=previewFake(server);preview.cards.set(own.id,[card(canonical)]);
  await openChannel(page,server);const row=await waitForPost(page,own.id), original=row.getByRole('link',{name:'A read worth sharing'});
  await original.waitFor();
  const edit=async body=>{
    const done=response(page,'POST');
    await row.getByRole('button',{name:'Message actions'}).press('Enter');
    await actions(page).getByRole('button',{name:'Edit',exact:true}).click();
    await row.getByRole('textbox',{name:'Edit message'}).fill(body);await row.getByRole('button',{name:'Save',exact:true}).click();
    expect((await done).status()).toBe(200);
  };
  await edit(`Now use ${second}`);
  const changed=row.getByRole('link',{name:'A new page'});await changed.waitFor();
  expect(await original.count()).toBe(0);
  expect(await row.locator('.body a').allTextContents()).toEqual([second]);
  await edit('No links left');
  await changed.waitFor({state:'detached'});
  await row.getByText('No links left',{exact:true}).waitFor();
  expect(await row.locator('.preview').count()).toBe(0);
  expect(preview.calls.filter(c=>c.method==='POST').map(({post,urls})=>[post,urls])).toEqual([[own.id,[second]],[own.id,[]]]);
}));
