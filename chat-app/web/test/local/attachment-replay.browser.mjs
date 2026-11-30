import {execFileSync} from 'node:child_process';
import {appendFileSync,cpSync,mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {afterAll,beforeAll,expect,test} from 'vitest';
import {dom,frame,launch,openChannel,postSelector,waitForPost,withChat} from './message-rig.mjs';

let browser, successor;
beforeAll(async()=>{
  successor=mkdtempSync(join(tmpdir(),'attachment-replay-'));
  cpSync(resolve(process.env.ATM_CHAT_TEST_DIST??'dist'),successor,{recursive:true});
  appendFileSync(join(successor,'index.html'),'\n<!-- waiting shell for attachment replay -->\n');
  execFileSync(process.execPath,['scripts/build-shell.mjs',successor]);
  browser=await launch();
});
afterAll(async()=>{try {await browser?.close();} finally {if(successor) rmSync(successor,{recursive:true,force:true});}});

const phone={viewport:{width:390,height:844},hasTouch:true,isMobile:true,serviceWorkers:'allow'};
const path='/fixture/receipt.txt', body='File handed off during the restart';
const phase=(page,name)=>dom(page,`#app[data-phase=${name}]`);
const controller=page=>page.evaluate(async()=>{
  await navigator.serviceWorker.ready;
  if(!navigator.serviceWorker.controller)
    await new Promise(resolve=>navigator.serviceWorker.addEventListener('controllerchange',resolve,{once:true}));
});

async function interrupted(page,server,kind) {
  const held=Promise.withResolvers(), accepted=Promise.withResolvers(), watchFirst=kind==='Watch first';
  const reqs=[], replay=[], original=[];let links=0, firstId;
  await page.routeWebSocket('**/ws',client=>{
    const link=client.connectToServer(), n=++links;
    client.onMessage(raw=>{
      const f=JSON.parse(String(raw));
      if(f.method==='channel.post'&&f.params.attachments) {
        reqs.push(f.params);
        if(reqs.length===1) {firstId=f.id;held.resolve(()=>link.send(raw));return;}
      }
      link.send(raw);
    });
    link.onMessage(raw=>{
      const f=JSON.parse(String(raw));
      if(watchFirst&&n===1&&f.type==='response'&&f.id===firstId) {accepted.resolve(f.result);return;}
      if(f.kind==='channel.posted'&&f.body?.client_key) {
        // The dev fake omits paths from Watch. All keyed posts in this rig are file fixtures.
        f.body.attachments=[path];
        if(n===1&&f.body.client_key===reqs[0]?.client_key) {
          if(!watchFirst) return; // Lose the commit event as well as the receipt.
          original.push(f.body);
        }
        if(n>1) replay.push(f.body);
        client.send(JSON.stringify(f));return;
      }
      client.send(raw);
    });
    link.onClose((code,reason)=>void client.close({code:code===1006||code===1005?undefined:code,reason}));
  });
  const outage=()=>{server.control.blocked=true;server.control.health='down';};
  server.control.drop=(f,result)=>{
    if(!watchFirst&&f.method==='channel.post'&&f.params.attachments&&reqs.length===1) {
      outage();accepted.resolve(result);return true;
    }
    return false;
  };
  server.control.http=(req,res)=>{
    if(req.method!=='POST'||req.url!=='/upload?name=receipt.txt') return false;
    req.resume();req.on('end',()=>res.writeHead(201,{'Content-Type':'application/json'}).end(JSON.stringify({path,size:7})));
    return true;
  };
  await openChannel(page,server);await controller(page);
  const form=page.locator('#channel-form'), draft=form.locator('textarea');
  await form.getByRole('button',{name:'Attach',exact:true}).tap();
  const chooser=page.waitForEvent('filechooser');
  await form.getByRole('button',{name:'Files',exact:true}).tap();
  await (await chooser).setFiles({name:'receipt.txt',mimeType:'text/plain',buffer:Buffer.from('fixture')});
  await dom(page,'#channel-form .picks .file-chip');await draft.fill(body);
  await form.locator('button[type=submit]').tap();const send=await held.promise;
  await form.getByText('Sending…',{exact:true}).waitFor();
  let post, proof;
  if(kind==='committed'||watchFirst) {
    send();post=(await accepted.promise).post_id;expect(post).toBeTruthy();
    proof={author:'owner',channel:'demo',thread:null,client_key:reqs[0].client_key,attachments:[path]};
    if(watchFirst) {
      await waitForPost(page,post);expect(original).toEqual([expect.objectContaining(proof)]);
      expect(await form.getByText('Sending…',{exact:true}).count()).toBe(1);
      outage();server.disconnect();
    }
  } else {
    outage();server.disconnect();
    if(kind!=='uncommitted') {
      const channel=kind==='another channel'?'demo/lead+owner':'demo';
      const client_key=kind==='different key'?'different-file-key':reqs[0].client_key;
      const row=server.fake.inject(channel,body,{author:'owner',attachments:[path]},client_key);
      if(channel==='demo') post=row.id;
      proof={author:'owner',channel,thread:null,client_key,attachments:[path]};
    }
  }
  await phase(page,'daemon-down');
  if(watchFirst) await form.getByText('Sending…',{exact:true}).waitFor({state:'hidden'});
  else await form.getByText('Not sure it sent.',{exact:true}).waitFor();
  server.control.health='up';server.control.blocked=false;
  await phase(page,'live');if(post) await waitForPost(page,post);
  expect(replay).toEqual(proof&&!watchFirst?[expect.objectContaining(proof)]:[]);
  expect(reqs).toHaveLength(1); // Reconnect must not resend an attachment.
  return {post,form,draft};
}

async function reloadAfterInterruption(page,server,kind) {
  const {post,form,draft}=await interrupted(page,server,kind);
  expect(await form.getByText('Not sure it sent.',{exact:true}).count()).toBe(0);
  expect(await form.locator('.picks .file-chip').count()).toBe(0);
  expect(await draft.inputValue()).toBe('');
  server.publish(successor);
  await page.evaluate(async()=>{const reg=await navigator.serviceWorker.getRegistration();await reg.update();});
  await dom(page,'#update-banner:not([hidden])');
  const navigation=page.waitForResponse(r=>r.request().isNavigationRequest()&&r.request().resourceType()==='document');
  await page.locator('#update-reload').tap();const response=await navigation;
  expect(await response.text()).toContain('<!-- waiting shell for attachment replay -->');
  await phase(page,'live');await page.locator('#update-banner').waitFor({state:'hidden'});
  await waitForPost(page,post);expect(await page.locator(postSelector(post)).count()).toBe(1);
}

test('an attachment confirmed by Watch replay clears the composer and enables the first worker Reload tap',()=>withChat(browser,(page,server)=>reloadAfterInterruption(page,server,'committed'),phone));
test('an attachment Watch commit before the lost receipt enables the first worker Reload tap',()=>withChat(browser,(page,server)=>reloadAfterInterruption(page,server,'Watch first'),phone));

test.each(['different key','another channel','uncommitted'])('attachment still offers Retry after reconnect (%s)',kind=>withChat(browser,async(page,server)=>{
  const {form,draft}=await interrupted(page,server,kind);await frame(page);
  expect(await form.getByText('Not sure it sent.',{exact:true}).count()).toBe(1);
  expect(await form.getByRole('button',{name:'Retry',exact:true}).isEnabled()).toBe(true);
  expect(await form.locator('.picks .file-chip').count()).toBe(1);
  expect(await draft.inputValue()).toBe(body);
},phone));
