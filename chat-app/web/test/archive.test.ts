import {expect,it} from 'vitest';
import {createArchive} from '../src/archive.ts';
import {pickerResults} from '../src/sidebar.ts';
import {projectSections} from '../src/sections.ts';
import type {ChannelRow} from '../src/wire.ts';

const dm:ChannelRow={id:'demo/lead+owner',kind:'direct',section:'lead',activity_seq:10,unread:4,members:[{address:'owner'},{address:'demo/lead'}],former:[],last_post:'m10',writable:true};
const room:ChannelRow={...dm,kind:'project',id:'demo',section:'channel'};
const stage:ChannelRow={...dm,id:'demo/a+demo/b',members:[{address:'demo/a'},{address:'demo/b'}],writable:false};
const rows=[room,dm,stage],layout={revision:4,sections:[{id:'s',name:'s',channels:[dm.id]}]};
it('filters the sidebar projection, not the source list or saved filing; activity is never restore',()=>{
  const ids=[room.id,dm.id,stage.id];
  const active=rows.filter(c=>!ids.includes(c.id));
  expect(projectSections(active,layout).main).toEqual([]);expect(projectSections(active,layout).custom[0]?.rows).toEqual([]);
  expect(pickerResults(rows,[],'',ids)).toEqual([]);
  expect(pickerResults([{...dm,unread:5,activity_seq:20}], [{agent_id:'demo/lead',state:'ready',activity:null}],'lead',ids).map(r=>r.action)).toEqual(['Archived · Open DM']);
  expect(projectSections(rows,layout).custom[0]?.rows).toEqual([dm]);expect(projectSections(rows).main).toContain(dm);
});
const base={revision:7,archived:['demo']};
function setup(responses:(Response|Error)[]) {
  const calls:RequestInit[]=[];const client=createArchive(async(path,init={})=>{
    expect(path).toBe('/settings/archive');expect(init).toMatchObject({cache:'no-store',mode:'same-origin',redirect:'error'});
    calls.push(init);const res=responses.shift();if(!res||res instanceof Error) throw res;return res;
  },()=>{});client.link('live',true);return {...client,calls};
}
it('ties edits including Undo to their snapshot, installs conflicts and requires explicit retry',async()=>{
  const latest={revision:8,archived:['demo','other']},c=setup([Response.json(base),Response.json(latest,{status:409}),Response.json({revision:9,archived:['other']})]);
  await c.refresh();expect(await c.commit(7,'demo')).toBeUndefined();expect(c.snapshot().layout).toEqual(latest);
  await c.commit(7,'demo');expect(c.calls).toHaveLength(2);expect(c.snapshot().message).toMatch(/Archived/);
  expect(await c.commit(8,'demo')).toBe(9);expect(JSON.parse(String(c.calls.at(-1)?.body))).toEqual({revision:8,archived:['other']});
});
it('does not replay a lost ack; keeps confirmed layout read-only when unavailable, clears on denial',async()=>{
  const c=setup([Response.json(base),new Error('lost'),Response.json({revision:8,archived:[]}), new Response(null,{status:503}),new Response(null,{status:403}),new Response(null,{status:404}),Response.json(base)]);
  await c.refresh();expect(await c.commit(7,'demo')).toBeUndefined();expect(c.calls.map(x=>x.method??'GET')).toEqual(['GET','PUT','GET']);
  expect(c.snapshot().layout?.archived).toEqual([]);await c.refresh();expect(c.snapshot()).toMatchObject({ready:false,layout:{revision:8}});
  await c.commit(8,'demo');for(const _ of [403,404]) {await c.refresh();expect(c.snapshot().layout).toBeUndefined();}
  c.link('offline',false);expect(c.link('live',true)).toBe(true);await c.refresh();expect(c.snapshot().layout).toEqual(base);
  c.link('origin',true);expect(c.snapshot().layout).toBeUndefined();
});
it('refuses invalid archive keys, duplicates and overflow without dropping old entries',async()=>{
  const archived=Array.from({length:200},(_,i)=>`room-${i}`),c=setup([Response.json({revision:0,archived}),Response.json({revision:1,archived:['dup','dup']})]);
  await c.refresh();for(const id of ['one-more','bad_id','a'.repeat(132)]) await c.commit(0,id);
  expect(c.calls).toHaveLength(1);await c.refresh();expect(c.snapshot()).toMatchObject({ready:false,layout:{revision:0,archived}});
});
