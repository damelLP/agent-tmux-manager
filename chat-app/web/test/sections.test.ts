import { expect, it } from 'vitest';
import { createSections, editSections, projectSections } from '../src/sections.ts';
import type { SectionLayout } from '../src/sections.ts';
import type { ChannelRow } from '../src/wire.ts';

const learning='97b32bff-e526-469c-b9b1-ea14d4bc8e10', builds='97b32bff-e526-469c-b9b1-ea14d4bc8e11';
const room=(id:string, activity_seq:number):ChannelRow=>({id,activity_seq,kind:'project',section:'channel',members:[{address:'owner'}],former:[],unread:0,writable:true});
const dm:ChannelRow={...room('demo/tutor+owner',10),kind:'direct',section:'direct',members:[{address:'demo/tutor'},{address:'owner'}],last_post:'m1'};
const base:SectionLayout={revision:7,sections:[{id:learning,name:'Learning',channels:['demo',dm.id,'absent','demo/lead+demo/tutor']}]};

it('projects only eligible rows and restores a missing row in saved order',()=>{
  const backstage:ChannelRow={...dm,id:'demo/lead+demo/tutor',members:[{address:'demo/lead'},{address:'demo/tutor'}],writable:false};
  const recent=[room('older',1),dm,backstage,room('demo',3),room('latest',9),{...dm,id:'demo/empty+owner',last_post:undefined}];
  const first=projectSections(recent,base);
  expect(first.main.map(r=>r.id)).toEqual(['latest','older']);
  expect(first.custom.map(s=>[s.name,s.rows.map(r=>r.id)])).toEqual([['Learning',['demo',dm.id]]]);
  expect(projectSections([...recent,room('absent',200)],base).custom[0]?.rows.map(r=>r.id)).toEqual(['demo',dm.id,'absent']);
  expect(base.sections[0]?.channels).toEqual(['demo',dm.id,'absent',backstage.id]);
});

it('applies each layout edit without mutating the confirmed snapshot',()=>{
  const make={type:'create',id:builds,name:'Builds'} as const;
  expect(editSections(base,make)?.[1]).toEqual({id:builds,name:'Builds',channels:[]});
  const added=editSections(base,{...make,channel:dm.id})!;
  expect(added.map(s=>s.channels)).toEqual([['demo','absent','demo/lead+demo/tutor'],[dm.id]]);
  const next={revision:8,sections:added};
  expect(editSections(next,{type:'rename',id:learning,name:'Course'})?.[0]).toEqual({...added[0],name:'Course'});
  expect(editSections(next,{type:'bump',id:learning,delta:-1})).toBeUndefined();
  expect(editSections(next,{type:'bump',id:builds,delta:-1})?.map(s=>s.id)).toEqual([builds,learning]);
  expect(editSections(next,{type:'move',channel:dm.id,to:builds})).toBeUndefined();
  expect(editSections(next,{type:'move',channel:'demo',to:builds})?.[1]?.channels).toEqual([dm.id,'demo']);
  const unfiled=editSections(next,{type:'move',channel:dm.id,to:null})!;
  expect(projectSections([room('demo',3),dm],{...next,sections:unfiled}).main.map(r=>r.id)).toEqual([dm.id]);
  const deleted=editSections(next,{type:'remove',id:learning})!;
  expect(projectSections([dm,room('demo',3)],{...next,sections:deleted}).main.map(r=>r.id)).toEqual(['demo']);
  expect(editSections(next,{type:'rename',id:builds,name:'Learning'})).toBeUndefined();
  expect(editSections(next,{type:'rename',id:builds,name:'é'.repeat(33)})).toBeUndefined();
  const full={revision:1,sections:Array.from({length:16},(_,i)=>({id:`00000000-0000-4000-8000-${String(i).padStart(12,'0')}`,name:`section ${i}`,channels:[]}))};
  expect(editSections(full,make)).toBeUndefined();
  expect(base.sections[0]?.channels).toContain(dm.id);
});

const third='97b32bff-e526-469c-b9b1-ea14d4bc8e12';
const positions={revision:7,sections:[
  {id:learning,name:'Learning',channels:['a','hidden','b']},
  {id:builds,name:'Builds',channels:['c']},
  {id:third,name:'Other',channels:[]},
]};
const move=(channel:string,to:string|null,at?:{channel:string;side:'before'|'after'}|null)=>editSections(positions,{type:'move',channel,to,at});

it('places chats around a visible anchor without losing hidden membership',()=>{
  expect(move('a',learning,{channel:'b',side:'after'})?.map(s=>s.channels)).toEqual([['hidden','b','a'],['c'],[]]);
  expect(move('b',builds,{channel:'c',side:'before'})?.map(s=>s.channels)).toEqual([['a','hidden'],['b','c'],[]]);
  expect(move('a',learning,null)?.at(0)?.channels).toEqual(['hidden','b','a']);
  expect(move('a',third,null)?.at(2)?.channels).toEqual(['a']);
  expect(move('a',null)?.at(0)?.channels).toEqual(['hidden','b']);
  expect(positions.sections.map(s=>s.channels)).toEqual([['a','hidden','b'],['c'],[]]);
});

it('rejects self, stale anchors, unchanged placement and a full destination',()=>{
  expect.soft(move('b',learning,{channel:'b',side:'before'})).toBeUndefined();
  expect.soft(move('b',learning,{channel:'hidden',side:'after'})).toBeUndefined();
  expect.soft(move('b',learning,null)).toBeUndefined();
  expect.soft(move('b',builds,{channel:'a',side:'before'})).toBeUndefined();
  expect.soft(move('b',builds,{channel:'missing',side:'after'})).toBeUndefined();
  expect.soft(move('b',null,{channel:'c',side:'before'})).toBeUndefined();
  const full={...positions,sections:[{id:builds,name:'Builds',channels:Array.from({length:128},(_,i)=>`chat-${i}`)}]};
  expect(editSections(full,{type:'move',channel:'a',to:builds,at:null})).toBeUndefined();
});

it('moves a section multiple positions while preserving its channels',()=>{
  const reorder=(id:string,before:string|null)=>editSections(positions,{type:'reorder',id,before});
  expect(reorder(third,learning)?.map(s=>[s.id,s.channels])).toEqual([[third,[]],[learning,['a','hidden','b']],[builds,['c']]]);
  expect(reorder(learning,null)?.map(s=>s.id)).toEqual([builds,third,learning]);
  expect(reorder(learning,builds)).toBeUndefined();
  expect(reorder(learning,learning)).toBeUndefined();
  expect(reorder(learning,'missing')).toBeUndefined();
  expect(reorder('missing',builds)).toBeUndefined();
});

function client(respond:(method:string, init:RequestInit)=>Response|Promise<Response>) {
  const calls: RequestInit[]=[];
  const io=createSections(async(input,init={})=>{
    expect(input).toBe('/settings/sections');expect(init).toMatchObject({mode:'same-origin',cache:'no-store',redirect:'error'});
    calls.push(init);return respond(init.method??'GET',init);
  },()=>{});
  io.link('live',true);
  return {...io,calls};
}
const rename={type:'rename',id:learning,name:'Updated'} as const;

it('installs the conflict snapshot and never replays an edit to a deleted destination',async()=>{
  const latest={revision:8,sections:[]};
  const io=client((method,init)=>{
    if(method==='GET') return Response.json(base);
    expect(JSON.parse(String(init.body))).toEqual({revision:7,sections:[{...base.sections[0],name:'Updated'}]});
    return Response.json(latest,{status:409});
  });
  await io.refresh();await io.commit(7,rename);await io.commit(7,rename);
  expect(io.calls.map(x=>x.method??'GET')).toEqual(['GET','PUT']);
  expect(io.snapshot().layout).toEqual(latest);
  expect(io.snapshot().message).toMatch(/another device/);
});

it('reconciles a lost save receipt with a GET, not a replay',async()=>{
  let stored=base;
  const io=client((method,init)=>{
    if(method==='GET') return Response.json(stored);
    stored={...JSON.parse(String(init.body)),revision:8};throw new TypeError('lost response');
  });
  await io.refresh();await io.commit(7,rename);
  expect(io.calls.map(x=>x.method??'GET')).toEqual(['GET','PUT','GET']);
  expect(io.snapshot().layout).toEqual({revision:8,sections:[{...base.sections[0],name:'Updated'}]});
  expect(io.snapshot().message).toMatch(/confirm/);
});

it('ignores old GET and PUT replies after losing identity or reconnecting',async()=>{
  const oldGet=Promise.withResolvers<Response>(), oldPut=Promise.withResolvers<Response>();
  let gets=0;
  const io=client(method=>method==='PUT'?oldPut.promise:++gets===1?oldGet.promise:Response.json(base));
  const get=io.refresh();io.link('identity',true);oldGet.resolve(Response.json(base));await get;
  expect(io.calls[0]?.signal?.aborted).toBe(true);
  expect(io.snapshot().layout).toBeUndefined();
  io.link('live',true);await io.refresh();
  const put=io.commit(7,rename);io.link('offline',false);io.link('live',true);await io.refresh();
  oldPut.resolve(Response.json({revision:8,sections:[]}));await put;
  expect(io.calls[2]?.signal?.aborted).toBe(true);
  expect(io.snapshot().layout).toEqual(base);
});

it('keeps only confirmed read-only state on malformed or unavailable data, then clears on denial',async()=>{
  const responses=[Response.json(base),Response.json({revision:9,sections:[{...base.sections[0],name:' ' }]}),new Response('<html>',{status:200}),new Response(null,{status:403})];
  const io=client(()=>responses.shift()!);
  await io.refresh();expect(io.snapshot().ready).toBe(true);
  for (let i=0;i<2;i++) {
    await io.refresh();expect(io.snapshot().layout).toEqual(base);expect(io.snapshot().ready).toBe(false);
    await io.commit(7,rename);
  }
  await io.refresh();expect(io.snapshot().layout).toBeUndefined();
  expect(io.calls.map(x=>x.method??'GET')).toEqual(['GET','GET','GET','GET']);
});

it('coalesces reads and refuses offline edits without sending a replacement',async()=>{
  const awaited=Promise.withResolvers<Response>(),io=client(()=>awaited.promise);
  const a=io.refresh();await io.refresh();awaited.resolve(Response.json(base));await a;
  io.link('offline',false);await io.commit(7,rename);await io.refresh();
  expect(io.calls).toHaveLength(1);
  expect(io.snapshot()).toMatchObject({ready:false,layout:base});
});
