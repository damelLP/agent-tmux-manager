// The parser can emit only these fixed tags. A string is prose; `text` is opaque.
export type Markup = string | {tag:'div'|'blockquote'|'ul'|'li'|'strong'|'em'|'s';children:Markup[]}
  | {tag:'table'|'thead'|'tbody'|'tr';children:Markup[]} | {tag:'th'|'td';align:string;children:Markup[]}
  | {tag:'ol';children:Markup[];start:number} | {tag:'pre';children:Markup[];lines?:number}
  | {tag:'code';text:string} | {tag:'a';text:string;href:string};

function text(out:Markup[], value:string) {
  if(!value) return;
  const last=out.at(-1);
  if(typeof last==='string') {out.pop();value=last+value;}
  out.push(value);
}

function link(value:string) {
  // Require an explicit authority; URL alone repairs missing slashes and strips some controls.
  if(!/^https?:\/\/[^/@?#]+(?:[/?#]|$)/i.test(value)||/[\s\\\x00-\x1f\x7f-\x9f]/.test(value)) return;
  try {return new URL(value).href;} catch { /* invalid destinations are literal */ }
}

function bareTarget(raw:string) {
  const excess=new Map<string,number>();
  let end=raw.length;
  for(;end>0;end--) {
    const tail=raw.charAt(end-1);
    if(/[.,;:!?]/.test(tail)) continue;
    const open='([{'.charAt(')]}'.indexOf(tail));
    if(!open) break;
    // Count each kind of bracket only once, and only if it appears in the suffix.
    const n=excess.get(tail)??raw.split(tail).length-raw.split(open).length;
    if(n<=0) break;
    excess.set(tail,n-1);
  }
  return raw.slice(0,end);
}

const inlineMarks=/(?<!`)`([^`]+)`(?!`)|!?\[([^\[\]]*)\]\(([^()]*)\)|(?<![^\s([<{"'])(https?:\/\/[^\s\x00-\x1f\x7f-\x9f"'<>`*]+)|([*_~])\5*/gi;
const word=/[\p{L}\p{N}_\ud800-\udfff]/u;
function inline(source:string):Markup[] {
  const out:Markup[]=[];
  let newline='';
  for(const line of source.split('\n')) {
    text(out,newline);newline='\n';
    const marks=[...line.matchAll(inlineMarks)] as (RegExpExecArray&{close?:number})[], closes=new Map<string,number>();
    // Collect nearest eligible closers so malformed runs do not cause suffix rescans.
    for(const mark of marks.reverse()) {
      const [raw,,,,,delimiter]=mark, at=mark.index;
      if(!delimiter||raw==='~'||raw.length>(delimiter==='_'?1:2)) continue;
      const before=line.charAt(at-1), after=line.charAt(at+raw.length);
      if(/\S/.test(after)&&(delimiter!=='_'||!word.test(before))) mark.close=closes.get(raw);
      if(/\S/.test(before)&&(delimiter!=='_'||!word.test(after))) closes.set(raw,at);
    }
    let cursor=0,end=-1,into=out;
    for(const mark of marks.reverse()) {
      const [raw,code,label,destination='',bare]=mark, at=mark.index;
      text(into,line.slice(cursor,at));cursor=at+raw.length;
      if(at===end) {into=out;end=-1;}
      else if(end===-1&&mark.close!==undefined) {
        into=[];out.push({tag:raw==='**'?'strong':raw==='~~'?'s':'em',children:into});end=mark.close;
      } else if(code!==undefined) into.push({tag:'code',text:code});
      else if(bare||label?.trim()&&!raw.startsWith('!')) {
        const target=bare?bareTarget(bare):destination, href=link(target);
        if(href) {
          into.push({tag:'a',text:label??target,href});
          if(bare) text(into,raw.slice(target.length));
        } else text(into,raw);
      } else text(into,raw);
    }
    text(out,line.slice(cursor));
  }
  return out;
}

function fenceKind(line:string):'bare'|'info'|undefined {
  if(/^```[\w+-]{0,24}[ \t]*$/.test(line)) return line.slice(3).trim()?'info':'bare';
}

export function quoteDraftRows(source:string):{text:string;quote:boolean}[]|undefined {
  if(source.length>16_384||!source.includes('>')) return;
  const lines=source.replace(/\r\n?/g,'\n').split('\n');
  if(lines.length>512) return;
  let fenced=false, hasQuote=false;
  const rows=lines.map(text=>{
    const fence=fenceKind(text), quote=!fenced&&text.startsWith('>');
    if(fence) fenced=!fenced||fence!=='bare';
    hasQuote ||= quote;
    return {text,quote};
  });
  if(hasQuote) return rows;
}

// Keep empty interior cells; only unescaped edge pipes are optional.
function cells(line:string,requirePipe=false) {
  const values:string[]=[];
  let value='',border=false;
  for(const part of line.trim().match(/\\[\\|]|[^|\\]+|[\\|]/g)??[]) {
    border=part==='|';
    if(border) {values.push(value.trim());value='';requirePipe=false;}
    else value+=part==='\\|'?'|':part;
  }
  if(!border) values.push(value.trim());
  if(line.trimStart().startsWith('|')) values.shift();
  return requirePipe?[]:values;
}
function tableHeader(line:string,delimiter='') {
  const indented=/^(?: {4}| {0,3}\t)/;
  if(!delimiter.includes('-')||/[^|:\t -]/.test(delimiter)||!line.trim()||indented.test(line)||indented.test(delimiter)) return;
  const header=cells(line,!delimiter.includes('|')), marks=cells(delimiter);
  if(header.length!==marks.length||!marks.every(mark=>/^:?-+:?$/.test(mark))) return;
  const align=marks.map(m=>m.endsWith(':')?m.startsWith(':')?'center':'right':m.startsWith(':')?'left':'');
  return {header,align};
}
const fenceMarker=/^[ \t]*(`{3,}|~{3,})/;
const tableBreak=/^ {0,3}(?:(?:-[ \t]*){3,}|(?:_[ \t]*){3,}|(?:\*[ \t]*){3,})$/;
const prefixPattern=/^(?:#{1,3} |> ?|(?:(\d{1,9})\.|[-*])[ \t](?=.*\S))/;
export function parseMessage(source:string,tables=false):Markup[] {
  const blocks:Markup[]=[];
  let run:string[]=[], tag:'ul'|'ol'|'blockquote'|'div'='div', start=1, opening:string|undefined;
  function flush() {
    if(!run.length) return;
    const children:Markup[]=tag==='ol'||tag==='ul'?run.map(s=>({tag:'li',children:inline(s)})):inline(run.join('\n'));
    blocks.push(tag==='ol'?{tag,children,start}:{tag,children});run=[];
  }
  const lines=source.replace(/\r\n?/g,'\n').split('\n');
  let padding=4096; // Bound generated cells independently of the text preview's byte limit.
  let fallback:string|undefined;
  for(let i=0;i<lines.length;i++) {
    const line=lines.at(i)??'';
    const fence=fenceKind(line);
    if(opening) { // A recognized opening line always begins with three backticks.
      if(fence==='bare') {
        const code=run.join('\n'), lines=run.length;
        blocks.push({tag:'pre',children:[{tag:'code',text:code}],lines:lines>12||code.length>1200?lines:undefined});
        run=[];opening=undefined;
      } else run.push(line);
      continue;
    }
    // In previews, fence-like lines outside the supported grammar stay prose, not tables.
    const [marker='',delimiter='']=tables?line.match(fenceMarker)??[]:[];
    if(fallback) {
      if(delimiter.startsWith(fallback)&&!/[^ \t]/.test(line.slice(marker.length))) {
        fallback=undefined;
        // Keep the base's literal block split at a bare triple marker without opening code.
        if(fence==='bare') {flush();blocks.push({tag:'div',children:[line]});continue;}
      }
    } else if(fence) {flush();opening=line;continue;}
    else if(delimiter) {
      // A matching backtick run on this line completes the example without opening a fallback.
      if(!line.slice(marker.length).match(/`+/g)?.includes(delimiter)) fallback=delimiter;
    }
    const [prefix='',number]=line.match(prefixPattern)??[];
    const table=tables&&!fallback&&!delimiter&&!prefix&&tableHeader(line,lines.at(i+1));
    if(table) {
      flush();i++;
      const row=(tag:'th'|'td',values:string[]):Markup=>({tag:'tr',children:table.align.map((align,col)=>
        ({tag,align,children:inline(values.at(col)??'')}))});
      const children:Markup[]=[{tag:'thead',children:[row('th',table.header)]}], body:Markup[]=[];
      for(let next=lines.at(i+1);next?.trim()&&!prefixPattern.test(next)&&!fenceMarker.test(next)&&!tableBreak.test(next);next=lines.at(i+1)) {
        const values=cells(next), missing=Math.max(0,table.header.length-values.length);
        if(missing>padding) break;
        padding-=missing;body.push(row('td',values));i++;
      }
      if(body.length) children.push({tag:'tbody',children:body});
      blocks.push({tag:'table',children});continue;
    }
    const value=line.slice(prefix.length);
    if(prefix.startsWith('#')) {flush();blocks.push({tag:'strong',children:inline(value)});continue;}
    const next=number?'ol':prefix.startsWith('>')?'blockquote':prefix?'ul':'div';
    if(tag!==next||!run.length) {flush();tag=next;start=Number(number);}
    run.push(value);
  }
  if(opening===undefined) flush();
  else blocks.push({tag:'div',children:[[opening,...run].join('\n')]});
  return blocks;
}
