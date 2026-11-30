import { isPhoto } from './photos.ts';
import type { ChatState } from './state.ts';
import { attachmentName, beforeId } from './wire.ts';
import type { PostId, PostRow } from './wire.ts';

export type DetailFile = {key:string;path:string;post:PostId;name:string;author:string;postedAt:string;photo:boolean};
export function detailFiles(channel:string,histories:ChatState['histories'],heads:ChatState['heads']):DetailFile[] {
  const newest=new Map<PostId,{row:PostRow;seq:number}>();
  for(const rows of [...Array.from(histories.values(),h=>h.rows),heads]) for(const [id,copy] of rows) {
    const old=newest.get(id);
    if(copy.row.channel===channel&&(!old||copy.seq>old.seq||copy.seq===old.seq&&copy.row.removed)) newest.set(id,copy);
  }
  const rows=[...newest.values()].sort((a,b)=>beforeId(a.row.id,b.row.id)?1:-1);
  return rows.flatMap(({row:{id,author,posted_at:postedAt,removed,attachments}})=>removed?[]:attachments.flatMap((path,i)=>{
    const name=attachmentName(path);
    return name?[{key:`${id}:${i}`,path,post:id,name,author,postedAt,photo:isPhoto(name)}]:[];
  }));
}
