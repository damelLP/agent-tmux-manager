import { afterAll, beforeAll, expect, test } from 'vitest';
import { dom, launch, openChannel, openThread, postSelector, waitForPost, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const phone={isMobile:true,hasTouch:true}; // withChat defaults to 412 px.
const desktop={viewport:{width:1897,height:915}};
const choice=(row,name='First sample')=>row.getByRole('button',{name,exact:true});
const controls='.opts button';
const mutations=server=>server.frames.filter(f=>['decision.resolve','decision.withdraw','channel.post'].includes(f.method))
  .map(({method,params})=>({method,params}));
function seed(server,channel='demo',provisional=false) {
  const title='Which approach should we use?';
  const root=server.fake.inject(channel,title,{kind:'question'});
  const id=server.fake.ask(title,provisional,{channel,post_id:root.id});
  const reply=server.fake.inject(channel,'A reply with a different question',{kind:'question',thread:root.id});
  return {root,id,reply};
}
const withoutControls=(id,list)=>`${postSelector(id,list)}:not(:has(${controls}))`;

test.each(['demo','demo/lead+owner'])('on a phone the linked %s thread root answers once, not Home or its reply',channel=>withChat(browser,async(page,server)=>{
  const {root,id,reply}=seed(server,channel);
  // Even an explicit link to a reply must not turn that reply into an answer surface.
  server.fake.ask(reply.body,false,{channel,post_id:reply.id});
  await page.goto(server.origin);
  const link=`#app[data-phase="live"] #channels [data-channel="${channel}"]`;
  await dom(page,link);
  const home=page.getByRole('complementary',{name:'Conversations'});
  expect(await choice(home).count()).toBe(0);
  expect(await home.getByText(root.body,{exact:true}).count()).toBe(0);
  await page.locator(link).tap();
  await openThread(page,root.id);
  const threadRoot=await waitForPost(page,root.id,'replies');
  const threadReply=await waitForPost(page,reply.id,'replies');
  expect(await threadReply.locator(controls).count()).toBe(0);
  const answer=choice(threadRoot);
  expect(await answer.isVisible()).toBe(true);
  await answer.tap();
  await dom(page,withoutControls(root.id,'replies'));
  await page.locator('#thread-back').tap();
  await dom(page,'#app[data-pane="channel"]');
  expect(await page.locator(postSelector(root.id)).locator(controls).count()).toBe(0);
  expect(mutations(server)).toEqual([{method:'decision.resolve',params:{id,option:'First sample'}}]);
},phone));

test('a remote close dismisses a stale thread confirmation and removes both copies’ choices',()=>withChat(browser,async(page,server)=>{
  const {root,id}=seed(server,'demo/lead+owner',true);
  await openChannel(page,server,root.channel);
  await openThread(page,root.id);
  const overrule=choice(await waitForPost(page,root.id,'replies'),'Overrule: Second sample');
  const dialog=page.locator('#decision-confirm');
  expect(await overrule.isVisible()).toBe(true);
  await overrule.tap();
  expect(await choice(dialog,'Confirm overrule').isVisible()).toBe(true);
  await choice(dialog,'Cancel').tap();
  expect(await overrule.evaluate(b=>b===document.activeElement)).toBe(true);
  await overrule.tap();
  expect(await dialog.isVisible()).toBe(true);
  // Another client closes it while our confirmation is still open.
  const result=server.fake.call('decision.resolve',{id,option:'First sample'});
  expect(result.decision.status).toBe('resolved');
  await dom(page,'#decision-confirm:not([open])');
  expect(await page.locator(postSelector(root.id,'replies')).locator(controls).count()).toBe(0);
  expect(await page.locator(postSelector(root.id)).locator(controls).count()).toBe(0);
  expect(await page.locator('#thread-title').evaluate(h=>h===document.activeElement)).toBe(true);
  expect(mutations(server)).toEqual([]);
},phone));

test.each(['accepted','uncertain'])('desktop copies share the same held answer and its %s result',outcome=>withChat(browser,async(page,server)=>{
  const {root,id}=seed(server);
  const held=Promise.withResolvers(), writes=[];
  await page.routeWebSocket('**/ws',client=>{
    const upstream=client.connectToServer();
    upstream.onMessage(raw=>client.send(raw));
    client.onMessage(raw=>{
      const f=JSON.parse(String(raw));
      if(f.method==='decision.resolve') {
        writes.push(f.params);
        if(writes.length===1) {
          held.resolve({accept:()=>upstream.send(raw),uncertain:()=>client.send(JSON.stringify({type:'response',id:f.id,
            error:{code:'timeout',message:'Synthetic uncertain answer'}}))});
          return;
        }
      }
      upstream.send(raw);
    });
  });
  await openChannel(page,server);
  const main=await waitForPost(page,root.id);
  await openThread(page,root.id);
  const thread=await waitForPost(page,root.id,'replies'), copies=[main,thread];
  for(const row of copies) expect(await choice(row).isVisible()).toBe(true);
  await choice(thread).click();
  const release=await held.promise, params={id,option:'First sample'};
  for(const row of copies) {
    expect(await row.getByText('Checking answer…',{exact:true}).isVisible()).toBe(true);
    expect(await row.locator(`${controls}:not(:disabled)`).count()).toBe(0);
  }
  await choice(main,'Second sample').evaluate(button=>button.click()); // Native click of a disabled twin is a no-op.
  expect(writes).toEqual([params]);
  if(outcome==='uncertain') {
    release.uncertain();
    await thread.getByText("Couldn't confirm that answer.",{exact:true}).waitFor();
    for(const row of copies) {
      expect(await row.getByText("Couldn't confirm that answer.",{exact:true}).isVisible()).toBe(true);
      expect(await row.locator(`${controls}:not(:disabled)`).allTextContents()).toEqual(['Retry']);
    }
    expect(writes).toEqual([params]);
    await choice(main,'Retry').click();
  } else release.accept();
  await dom(page,withoutControls(root.id,'replies'));await dom(page,withoutControls(root.id));
  expect(writes).toEqual(outcome==='uncertain'?[params,params]:[params]);
  expect(mutations(server)).toEqual([{method:'decision.resolve',params}]);
},desktop));
