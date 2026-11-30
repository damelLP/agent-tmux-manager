import { expect, it } from 'vitest';
import { allowedOptions, cards, initial, reduce, roots, scopeKey } from '../src/state.ts';
import type { ChannelRow, DecisionRow, PostRow } from '../src/wire.ts';
import { decodeResult } from '../src/wire.ts';
import { captured } from './fixtures/atmd-aefd6014.ts';
import * as state from '../src/state.ts';
import * as sidebar from '../src/sidebar.ts';

const channel: ChannelRow = {id:'demo',kind:'project',section:'channel',members:[{address:'owner'}],former:[],writable:true,activity_seq:11,unread:7};
const question: DecisionRow = {id:'d8',post_id:'m9',channel:'demo',status:'pending',request:{requester:'demo/lead',title:'Ready?',context:'',options:['Yes','Not yet']}};
const row: PostRow = {id:'m9',channel:'demo',author:'demo/lead',kind:'question',body:'Ready?',posted_at:'2026-01-01T12:00:00Z',attachments:[],mentions:[],replies:0};

it('orders rooms and posted owner DMs together without treating seats as conversations',()=>{
  const pair=(id:string,activity_seq:number,last_post?:ChannelRow['last_post'],writable=true):ChannelRow=>
    ({...channel,id,activity_seq,last_post,writable,kind:'direct',section:'direct',members:id.split('+').map(address=>({address}))});
  const inbound=pair('learning/subject-tutor+owner',27,'m23'), empty={...pair('quiet/facilitator+owner',40),section:'lead' as const};
  const crossed=pair('beta/coach+demo/coach',41,'m39',false), system={...pair('owner+system',9,'m8'),section:'system' as const};
  const rooms=[channel,{...channel,id:'empty-room',activity_seq:0,unread:0}];
  const channels=[...rooms,empty,inbound,crossed,system];
  const agents=['learning/subject-tutor','beta/subject-tutor',...Array.from({length:98},(_,i)=>`quiet/seat-${i}`)]
    .map(agent_id=>({agent_id,state:'ready',activity:null}));
  expect(sidebar.recentConversations(channels).map(c=>c.id)).toEqual(['learning/subject-tutor+owner','demo','owner+system','empty-room']);
  expect(sidebar.recentConversations([empty])).toEqual([]);
  expect(sidebar.pickerResults(channels,agents,'  SuBJeCT Tutor ').map(({address,action})=>[address,action]))
    .toEqual([['beta/subject-tutor','Message person'],['learning/subject-tutor','Open DM']]);
  for(const query of ['demo/coach','beta/coach+demo/coach'])
    expect(sidebar.pickerResults(channels,agents,query)).toMatchObject([{project:'beta',address:'beta/coach + demo/coach',action:'Read only'}]);
  expect(sidebar.pickerResults(channels,agents,'quiet/facilitator')).toMatchObject([{name:'Facilitator · Lead',channel:'quiet/facilitator+owner'}]);
  expect(sidebar.pickerResults(channels,agents,'quiet').every(r=>r.action!=='Open room')).toBe(true);
  expect(sidebar.pickerResults(channels,agents,'')[0]).toMatchObject({channel:'learning/subject-tutor+owner'});
});

it('keeps the recipient and canonical draft scope through reset and promotes only when listed',()=>{
  const id='beta/subject-tutor+owner', recipient='beta/subject-tutor';
  const pending={...initial(),channel:id,recipient,pane:'channel' as const};
  const reset=reduce(pending,{type:'reset'});
  const next=reduce(reset,{type:'channels',seq:5,rows:[channel]});
  expect(next.channel).toBe(id);expect(next.recipient).toBe(recipient);
  expect(next.channels).toEqual([channel]);
  const row:ChannelRow={...channel,id,last_post:'m10',kind:'direct',members:[{address:recipient},{address:'owner'}]};
  const listed=reduce(next,{type:'channels',seq:11,rows:[channel,row]});
  expect(listed.channel).toBe(id);expect(listed.recipient).toBeUndefined();
  expect(state.sameView(next,listed)).toBe(true);
});

it('shows open questions with or without a conversation, regardless of channel unread', () => {
  const a = reduce(initial(),{type:'channels',seq:11,rows:[channel]});
  const open=decodeResult('decision.list',captured.decisionLastPage.result)?.decisions ?? [];
  const b = reduce(a,{type:'decisions',rows:[question,...open,{...question,id:'d11',status:'resolved'}]});
  expect(cards(b).map(x=>x.id)).toEqual(['d8','d28']);
  expect(b.channels[0]?.unread).toBe(7);
  expect(allowedOptions(question)).toEqual(['Yes','Not yet']);
  expect(allowedOptions({...question,status:'taken_provisionally',provisional:{option:'Not yet'}})).toEqual(['Yes','Not yet']);
  expect(allowedOptions({...question,status:'taken_provisionally'})).toEqual([]);
  expect(allowedOptions({...question,status:'taken_provisionally',provisional:{option:'Other'}})).toEqual([]);
  expect(allowedOptions({...question,status:'expired'})).toEqual([]);
});

it.each([true,false])('keeps Settings when the selected channel is gone (replacement: %s)',replacement=>{
  const selected={...initial(),pane:'settings',channel:'demo',channels:[channel]} as const;
  const rows=replacement?[{...channel,id:'new'}]:[];
  const s=reduce({...selected,channels:[channel]}, {type:'channels',seq:12,rows});
  const want={pane:'settings',channel:replacement?'new':undefined,thread:undefined};
  expect(s).toMatchObject({pane:want.pane,channel:want.channel});
  expect(state.restoreView(s,selected)).toEqual(want);
});

it('does not monitor a DM peer in Settings',()=>{
  const id='demo/lead+owner';
  const dm:ChannelRow={...channel,id,kind:'direct',section:'lead',members:[{address:'demo/lead'},{address:'owner'}]};
  const view={...initial(),channel:id,channels:[dm]};
  expect(state.watchSeats({...view,pane:'channel'})).toEqual(['demo/lead']);
  expect(state.watchSeats({...view,pane:'settings'})).toEqual([]);
});

it('retains all options of a real provisional decision with a valid pick', () => {
  const row=decodeResult('decision.list',captured.decisionProvisional.result)?.decisions.at(0);
  if(!row) throw new Error('missing provisional fixture');
  expect(row.status).toBe('taken_provisionally');
  expect(allowedOptions(row)).toEqual(['First sample','Second sample']);
});

it('retains newer reply metadata and chronological IDs across overlapping pages', () => {
  const key = scopeKey('demo');
  const a = reduce(initial(),{type:'history',key,seq:20,rows:[{...row,replies:2}],older:true});
  const b = reduce(a,{type:'history',key,seq:19,rows:[{...row,id:'m10'},row]});
  expect(roots(b,key).map(x=>[x.id,x.replies])).toEqual([['m9',2],['m10',0]]);
  expect(b.histories.get(key)?.older).toBe(true);
});

it('highlights resolved incoming owner mentions, not own posts or literal text',()=>{
  const tagged:PostRow={...row,body:'Please check @owner',mentions:['owner']};
  const dm={...tagged,channel:'demo/lead+owner'};
  const variants:PostRow[]=[tagged,dm,{...dm,author:'owner'},{...dm,body:'A plain DM',mentions:[]},
    {...dm,body:'Literal `@owner`',mentions:[]},{...row,mentions:[{seat:'demo/owner'}]}];
  expect(variants.map(post=>state.incomingOwnerMention(post))).toEqual([true,true,false,false,false,false]);
});

it('shows only explicitly shared replies in the main DM and both replies in their thread',()=>{
  const shared={...row,id:'m12',thread:'m9',shared:true} as const;
  const plain={...row,id:'m10',thread:'m9'} as const;
  let s=state.reduce(state.initial(),{type:'history',seq:12,key:state.scopeKey('demo'),rows:[row,shared]});
  s=state.reduce(s,{type:'history',seq:13,key:state.scopeKey('demo','m9'),rows:[plain,{...shared,shared:undefined}]});
  expect(state.timeline(s,{...channel,kind:'direct'})).toEqual([row,shared]);
  expect(roots(s,scopeKey('demo','m9')).map(p=>p.id)).toEqual([plain.id,shared.id]);
});

it('keeps thread-only rows out of the DM even when several root scopes are loaded',()=>{
  const root={...row,replies:2}, other={...row,id:'m11' as const};
  const put=(s:state.ChatState,key:string,rows:PostRow[])=>reduce(s,{type:'history',seq:30,key,rows});
  let s=put(initial(),scopeKey('demo'),[other,root]);
  s=put(s,scopeKey('demo','m9'),[{...row,id:'m12',thread:'m9'},{...row,id:'m10',thread:'m9'}]);
  s=put(s,scopeKey('demo','m3'),[{...row,id:'m13',thread:'m3'}]);
  s=put(s,scopeKey('foreign','m9'),[{...row,id:'m14',channel:'foreign',thread:'m9'}]);
  expect(state.timeline(s,{...channel,kind:'direct'}).map(r=>r.id)).toEqual(['m9','m11']);
  expect(state.timeline(s,channel).map(r=>r.id)).toEqual(['m9','m11']);
});
