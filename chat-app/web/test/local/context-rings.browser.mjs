import {join} from 'node:path';
import {afterAll,beforeAll,expect,it} from 'vitest';
import {dom,frame,launch,withChat} from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const chief='demo/chief+owner', lead='demo/lead+owner', pair='demo/lead+demo/worker';
const long='demo/an-extraordinarily-long-agent', longDm=long+'+owner';
const homeRow=(page,id)=>page.locator(`#channels button[data-channel="${id}"]`);
const requests=server=>server.frames.filter(f=>f.method==='org.tree');
const ring=loc=>loc.locator('.ring');
const band=(loc,value)=>loc.locator(`[data-band="${value}"] .ring`);
const circle=(loc,n)=>ring(loc).locator('circle').nth(n);
const members=page=>page.locator('#details-info');
const member=(page,name)=>members(page).locator('li').filter({has:page.getByText(name,{exact:true})});
const shot=async(page,scene,width)=>{
  if(process.env.ATM_CHAT_TEST_SHOTS) {
    await frame(page);await page.screenshot({path:join(process.env.ATM_CHAT_TEST_SHOTS,`context-${scene}-${width}.png`)});
  }
};
function project(lead=79.9,empty='ready') {
  const rows=[['demo/lead',lead],['demo/worker',74],['demo/chief',86],['demo/survey',42.5],[long,86],['demo/empty',0,empty],
    ['demo/unbound',null],['demo/low-edge',49.9],['demo/mid-edge',50],['demo/full',100],['demo/owner',90],['demo/system',90]];
  return [{id:'demo',seats:rows.map(([agent_id,context_percentage,state='ready'])=>({agent_id,context_percentage,state}))},
    {id:'learning',seats:[{agent_id:'learning/subject-tutor',context_percentage:29,state:'ready'}]}];
}
function prep(server) {
  const fake=server.fake;fake.directory();
  fake.addChannel('demo','channel',['owner','demo/empty','demo/survey','demo/worker',long,'demo/unbound','demo/low-edge','demo/mid-edge','demo/full','demo/chief']);
  for(let n=0;n<36;n++) {
    const peer=`demo/test-peer-${n}`;fake.addChannel(peer+'+owner','direct',[peer,'owner']);
    fake.inject(peer+'+owner','Fixture row',{author:peer});
  }
  fake.inject('demo','A room update.',{author:'demo/worker',woke:['owner']});
  fake.inject('owner+system','A system notice.',{author:'system'});
  fake.addChannel(longDm,'direct',[long,'owner']);fake.inject(longDm,'A fixture with a long name.',{author:long,woke:['owner']});
  fake.inject(chief,'Status for the next run.',{author:'demo/chief',woke:['owner']});
  fake.inject(lead,'Latest status.',{author:'demo/lead',woke:['owner']});
  fake.setContextProjects(project());
}
async function showMembers(page) {
  await page.getByRole('button',{name:/^Details for /}).click();
  await page.locator('#details').getByRole('button',{name:'Members',exact:true}).click();
}

it.each([412,1897])('paints rings beside single names, with visible and accessible context at %i px',width=>withChat(browser,async(page,server)=>{
  prep(server);await page.clock.install();await page.goto(server.origin);
  await dom(page,`#app[data-phase="live"] [data-channel="${lead}"]`);
  const rail=homeRow(page,lead), longRow=homeRow(page,longDm), title=page.locator('#channel-title');
  expect(await ring(rail).count()).toBe(1); // Red on the old shell, before waiting for a sample.
  await page.getByRole('button',{name:/^demo lead 79% context used\b/}).waitFor();
  expect(await band(rail,'mid').count()).toBe(1);
  expect(await circle(rail,1).getAttribute('stroke-dasharray')).toBe('79 100');
  expect(await ring(rail).getAttribute('aria-hidden')).toBe('true');
  expect(await requests(server).map(f=>f.params)).toEqual([{}]);
  for(const id of ['demo','owner+system',pair]) expect(await ring(homeRow(page,id)).count()).toBe(0);
  expect(await longRow.evaluate(row=>{
    const name=row.querySelector('.meter span').getBoundingClientRect();
    const svg=row.querySelector('.ring').getBoundingClientRect(), badge=row.querySelector('.badge').getBoundingClientRect();
    const box=row.getBoundingClientRect();
    return name.right<=svg.left&&svg.right<=badge.left&&badge.right<=box.right&&svg.width===14;
  })).toBe(true);
  await shot(page,'home',width);

  const scroll=await rail.evaluate(row=>{
    window.contextRail={row,ring:row.querySelector('svg')};
    row.focus({preventScroll:true});const pane=document.getElementById('side-log');pane.scrollTop=110;return pane.scrollTop;
  });
  expect(scroll).toBeGreaterThan(0);
  server.fake.setContextProjects(project(80));await page.clock.fastForward(60_000);await band(rail,'high').waitFor();
  expect(await rail.evaluate(row=>row===window.contextRail.row&&row===document.activeElement&&row.querySelector('svg')===window.contextRail.ring)).toBe(true);
  expect(await page.locator('#side-log').evaluate(node=>node.scrollTop)).toBe(scroll);
  expect(requests(server)).toHaveLength(2);

  await homeRow(page,chief).click();
  await page.getByRole('heading',{name:'demo chief 86% context used',exact:true}).waitFor();
  expect(await page.locator('#channel-people').textContent()).toBe('86% context used');
  expect(await page.locator('#channel-people').getAttribute('aria-hidden')).toBe('true');
  expect(await title.locator('.meter span').first().evaluate(n=>n.scrollWidth===n.clientWidth)).toBe(true);
  expect(await band(title,'high').count()).toBe(1);
  expect(await page.locator('#posts .ring,#thread-title .ring').count()).toBe(0);
  await shot(page,'dm',width);
  if(width===412) {await page.goBack();await dom(page,'#app[data-pane="home"]');}
  await homeRow(page,'demo').click();await dom(page,'#app[data-pane="channel"]');
  expect(await title.textContent()).toBe('#demo');expect(await ring(title).count()).toBe(0);
  expect(await ring(page.locator('#channel-people')).count()).toBe(0);
  if(width===412) {
    const count=requests(server).length;
    await page.clock.fastForward(120_000);await frame(page);
    expect(requests(server)).toHaveLength(count); // Hidden rail is not demand.
  }
  await showMembers(page);
  await band(member(page,'empty'),'low').waitFor();
  for(const [name,value,state] of [['empty',0,'low'],['survey',42,'low'],['worker',74,'mid'],[long.slice(5),86,'high'],['low-edge',49,'low'],['mid-edge',50,'mid'],['full',100,'high']]) {
    const row=member(page,name);
    expect(await band(row,state).count()).toBe(1);
    expect(await row.getByText(`${value}% context used`,{exact:true}).count()).toBe(1);
    expect(await circle(row,1).getAttribute('stroke-dasharray')).toBe(`${value} 100`);
  }
  await band(member(page,'unbound'),'unknown').waitFor();
  expect(await ring(member(page,'You')).count()).toBe(0);
  expect(await ring(member(page,'chief')).count()).toBe(0); // Former seat, even with a number in the tree.
  const track=async name=>circle(member(page,name),0).evaluate(node=>getComputedStyle(node).strokeDasharray);
  expect(await track('empty')).toBe('none');expect(await track('unbound')).not.toBe('none');
  expect(await circle(member(page,'unbound'),1).evaluate(node=>getComputedStyle(node).strokeDasharray)).toBe('0px, 100px');
  await shot(page,'members',width);
  await page.emulateMedia({forcedColors:'active'});
  expect(await circle(member(page,'survey'),0).evaluate(node=>getComputedStyle(node).stroke===getComputedStyle(node).color)).toBe(true);
  expect(await track('unbound')).not.toBe('none');
  await page.emulateMedia({forcedColors:'none'});
  await ring(member(page,'empty')).evaluate(svg=>{window.emptyContextRing=svg;});
  server.fake.setContextProjects(project(80,'clearing'));
  await page.clock.fastForward(60_000);await band(member(page,'empty'),'unknown').waitFor();
  expect(await ring(member(page,'empty')).evaluate(svg=>svg===window.emptyContextRing)).toBe(true);
  expect(await member(page,'empty').getByText('Context unavailable',{exact:true}).count()).toBe(1);
  expect(await track('empty')).not.toBe('none');

  if(width===412) {await page.goBack();await dom(page,'#app[data-pane="channel"]');await page.goBack();await dom(page,'#app[data-pane="home"]');}
  await page.locator('#channels summary').first().click();await homeRow(page,pair).click();
  await dom(page,'#channel-readonly:not([hidden])');expect(await ring(title).count()).toBe(0);
  await shot(page,'pair',width);
  await showMembers(page);expect(await ring(members(page)).count()).toBe(2);
}, {viewport:{width,height:width===412?915:1100},isMobile:width===412,hasTouch:width===412}));

it('gives a picker-only client one sample for agent results, not rooms',()=>withChat(browser,async(page,server)=>{
  server.fake.directory();server.fake.setContextProjects(project());
  for(const id of [chief,lead,'demo/subject-tutor+owner']) server.fake.addChannel(id,'direct',[id.split('+owner')[0],'owner']);
  await page.goto(server.origin);await dom(page,'#app[data-phase="live"]');
  expect(requests(server)).toHaveLength(0);
  await page.getByRole('button',{name:/New message/}).click();
  const search=page.getByRole('combobox');await search.fill('learning/subject-tutor');
  const person=page.getByRole('option',{name:/Subject tutor.*learning\/subject-tutor/i});
  await person.waitFor();expect(await ring(person).count()).toBe(1);
  await page.getByRole('option',{name:/Subject tutor 29% context used/}).waitFor();
  await search.fill('learning');
  const room=page.getByRole('option',{name:/#learning/});await room.waitFor();expect(await ring(room).count()).toBe(0);
  expect(requests(server)).toHaveLength(1);
}));
