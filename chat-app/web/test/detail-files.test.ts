import { expect, it } from 'vitest';
import { detailFiles } from '../src/detail-files.ts';
import { initial, reduce, scopeKey } from '../src/state.ts';
import type { PostId, PostRow } from '../src/wire.ts';

const row=(id:PostId,attachments:string[],extra:Partial<PostRow>={}):PostRow=>({
  id,channel:'demo',author:'demo/lead',kind:'note',body:'',attachments,mentions:[],replies:0,
  posted_at:'2026-01-01T12:00:00Z',...extra,
});
const shared=row('m9',['/original/shared.MD','/original/figure.PNG'],{thread:'m7',shared:true});
const main=scopeKey('demo'), thread=scopeKey('demo','m7');
const history=(key:string,seq:number,rows:PostRow[])=>({type:'history' as const,key,seq,rows});
const project=(...pages:ReturnType<typeof history>[])=>{
  const {histories,heads}=pages.reduce(reduce,initial());
  return detailFiles('demo',histories,heads);
};

it('includes_once_and_uses_the_newest_post_copy',()=>{
  expect(project(history(main,6,[shared]),history(thread,7,[shared]))).toEqual([
    {key:'m9:0',post:'m9',path:'/original/shared.MD',name:'shared.MD',author:'demo/lead',postedAt:shared.posted_at,photo:false},
    {key:'m9:1',post:'m9',path:'/original/figure.PNG',name:'figure.PNG',author:'demo/lead',postedAt:shared.posted_at,photo:true},
  ]);
  const removed={...shared,removed:true as const,attachments:[]};
  expect(project(history(main,8,[removed]),history(thread,7,[shared]))).toEqual([]);
  expect(project(history(main,8,[removed]),history(thread,8,[shared]))).toEqual([]);
  expect(project(history(main,6,[shared]),history(thread,9,[{...shared,attachments:['figure.PNG']}]))
    .map(f=>[f.key,f.path])).toEqual([['m9:0','figure.PNG']]);
});

it('keeps both posts that used the same name and excludes other channels',()=>{
  expect(project(history(main,4,[row('m8',['/old/report.md']),row('m10',['/new/report.md'])]),
    history(scopeKey('elsewhere'),4,[row('m11',['elsewhere.txt'],{channel:'elsewhere'})]))
    .map(f=>[f.post,f.name])).toEqual([['m10','report.md'],['m8','report.md']]);
});

it('includes loaded head-only roots from the selected channel',()=>{
  const heads=new Map([
    ['m7',{seq:12,row:row('m7',['/files/older-root.txt'])}],
    ['m8',{seq:12,row:row('m8',['/files/other.txt'],{channel:'other'})}],
  ] as const);
  expect(detailFiles('demo',initial().histories,heads).map(f=>[f.post,f.name])).toEqual([['m7','older-root.txt']]);
});

it('merges overlapping heads by sequence and lets tombstones win ties',()=>{
  const gone=(id:PostId)=>row(id,[],{removed:true});
  const live=(id:PostId)=>row(id,['/old/report.md']);
  const state=reduce(initial(),history(main,8,[live('m7'),gone('m8'),live('m9'),live('m10'),gone('m11')]));
  const heads=new Map([
    ['m7',{seq:9,row:gone('m7')}], // Newer head tombstone.
    ['m8',{seq:7,row:live('m8')}], // Newer history tombstone.
    ['m9',{seq:8,row:gone('m9')}], // Head tombstone wins a tie.
    ['m10',{seq:7,row:row('m10',['/old/stale.txt'])}],
    ['m11',{seq:8,row:live('m11')}], // History tombstone wins a tie.
  ] as const);
  expect(detailFiles('demo',state.histories,heads).map(f=>[f.post,f.name])).toEqual([['m10','report.md']]);
});
