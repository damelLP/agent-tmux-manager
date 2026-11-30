import { expect, it } from 'vitest';
import { parseMessage, quoteDraftRows } from '../src/markup.ts';
import type { Markup } from '../src/markup.ts';

const el = (tag:string,...children:Markup[]) => ({tag,children});
const code = (text:string) => ({tag:'code' as const,text});
const pre = (text:string,lines?:number) => ({tag:'pre',children:[code(text)],lines});
const a = (text:string,href:string) => ({tag:'a' as const,text,href});

it('classifies block runs without losing lines',()=>{
  expect(parseMessage('first\r\nsecond\r> Quote\n> - literal\n- a\n* b\n3. three\n1. four\n  - indented')).toEqual([
    el('div','first\nsecond'), el('blockquote','Quote\n- literal'),
    el('ul',{tag:'li',children:['a']},{tag:'li',children:['b']}),
    {tag:'ol',start:3,children:[el('li','three'),el('li','four')]},el('div','  - indented'),
  ]);
  expect(parseMessage('>\n> > nested\n-word\n1.0')).toEqual([
    el('blockquote','\n> nested'),el('div','-word\n1.0'),
  ]);
  expect(parseMessage('- a\n\n- b').filter(b=>typeof b!=='string'&&b.tag==='ul')).toEqual([
    {tag:'ul',children:[el('li','a')]},{tag:'ul',children:[el('li','b')]},
  ]);
  expect(parseMessage('0. zero\n12. next\n1000000000. not a marker')).toEqual([
    {tag:'ol',start:0,children:[el('li','zero'),el('li','next')]},el('div','1000000000. not a marker'),
  ]);
});

function sentQuoteStarts(source:string) {
  let count=0;
  // Parse through each line end: adding a quoted row adds one line to the sent blockquotes.
  return [...source.matchAll(/\r\n?|\n|$/g)].flatMap(({index:end},row)=>{
    const next=parseMessage(source.slice(0,end)).reduce((lines,block)=>
      typeof block==='string'||block.tag!=='blockquote'?lines:
        lines+block.children.filter(part=>typeof part==='string').join('').split('\n').length,0);
    const added=next>count;count=next;
    return added?[row]:[];
  });
}

it.each([
  ['CRLF and closed fence',['plain','>','> first','>> nested','  > indented','```ts','> code','```\t','> tail',''].join('\r\n'),[1,2,3,8]],
  ['unclosed fence','```ts\n> literal\n```js\n> still literal',[]],
  ['unsupported fence','```with.dot\r> tail',[1]],
  ['indented and mid-line markers','ordinary > use\n > indented',[]],
] as const)('marks draft rows with the same quote starts as the sent parser (%s)',(_case,source,expected)=>{
  const rows=quoteDraftRows(source), marked=rows?.flatMap((row,i)=>row.quote?[i]:[])??[];
  expect(marked).toEqual(expected);
  expect(marked).toEqual(sentQuoteStarts(source));
  if(expected.length) expect(rows?.map(row=>row.text)).toEqual(source.split(/\r\n?|\n/));
  else expect(rows).toBeUndefined();
});

it('only decorates drafts within the character and row limits',()=>{
  expect(quoteDraftRows('>'+'x'.repeat(16_383))?.at(0)?.quote).toBe(true);
  expect(quoteDraftRows('>'+'x'.repeat(16_384))).toBeUndefined();
  expect(quoteDraftRows('>\n'.repeat(511))).toHaveLength(512);
  expect(quoteDraftRows('>\n'.repeat(512))).toBeUndefined();
});

it('makes one bold line per supported hash prefix',()=>{
  expect(parseMessage('# A\n## *B*\n### C\n#### D\n##no-space\n ## indented')).toEqual([
    el('strong','A'),el('strong',{tag:'em',children:['B']}),el('strong','C'),el('div','#### D\n##no-space\n ## indented'),
  ]);
});

it('preserves fenced code and leaves unclosed or unsupported fences literal',()=>{
  expect(parseMessage('```text\r\n  <b>\t\n> x\n\n* y\n```\t')).toEqual([pre('  <b>\t\n> x\n\n* y')]);
  expect(parseMessage('```\n```')).toEqual([pre('')]);
  expect(parseMessage('````\ntext\n````')).toEqual([el('div','````\ntext\n````')]);
  const rest='```ts\n**unfinished**\n- rest';
  expect(parseMessage(`**intro**\n${rest}`)).toEqual([
    el('div',{tag:'strong',children:['intro']}),el('div',rest),
  ]);
});

it.each([
  [Array(12).fill('code').join('\n'),undefined], [Array(13).fill('code').join('\n'),13],
  ['x'.repeat(1_200),undefined], ['x'.repeat(1_201),1],
] as const)('folds only above one of the code thresholds (%#)',(text,collapsedLines)=>{
  expect(parseMessage(`\`\`\`\n${text}\n\`\`\``)).toEqual([pre(text,collapsedLines)]);
});

it('pairs only supported one-line markers with code opaque',()=>{
  expect(parseMessage('**bold _flat_** *em* _again_ ` @owner <b> `')).toEqual([{tag:'div',children:[
    el('strong','bold _flat_'),' ',el('em','em'),' ',el('em','again'),' ',code(' @owner <b> '),
  ]}]);
  expect(parseMessage('**see `*literal*` and [checks](https://example.test)**')).toEqual([{tag:'div',children:[
    el('strong','see ',code('*literal*'),' and ',a('checks','https://example.test/')),
  ]}]);
  const malformed='***odd*** foo_bar_baz * split*\n*one\ntwo* **unclosed\nélève_x_y \n``literal``';
  expect(parseMessage(malformed)).toEqual([el('div',malformed)]);
  const dense='run: '+'* not ** _ '.repeat(1_350);
  expect(parseMessage(dense)).toEqual([el('div',dense)]);
  expect(parseMessage('**unclosed then _em_')).toEqual([{tag:'div',children:['**unclosed then ',el('em','em')]}]);
});

it('pairs double tildes on one line, keeping code and links opaque',()=>{
  expect(parseMessage('~~old~~ and ~~see [note](https://example.test/~me) `~~raw~~`~~')).toEqual([el('div',
    el('s','old'),' and ',el('s','see ',a('note','https://example.test/~me'),' ',code('~~raw~~')))]);
  expect(parseMessage('```\n~~code~~\n```')).toEqual([pre('~~code~~')]);
  const url='https://example.test/~~slug~~';
  expect(parseMessage(url)).toEqual([el('div',a(url,url))]);
});
it('leaves incomplete, single, oversized and whitespace-separated tilde runs literal',()=>{
  const input=['~one~','~~open','close~~','~~ spaced ~~','~~~wide~~~','~'.repeat(16_384),('~~x ').repeat(4_000)].join('\n');
  expect(parseMessage(input)).toEqual([el('div',input)]);
});

const cell=(tag:'th'|'td',align:string,...children:Markup[])=>({tag,align,children});
it('recognizes viewer tables with optional edge pipes, aligned columns and safe inline markup',()=>{
  const source='before\r\n**Check** | Result | Count\r\n:- | :-: | -:\r\n| `a\\|b` | [pass](https://example.test) | 4 | ignored |\r\nempty | |\r\n\r\nafter';
  expect(parseMessage(source,true)).toEqual([el('div','before'),el('table',
    el('thead',el('tr',cell('th','left',el('strong','Check')),cell('th','center','Result'),cell('th','right','Count'))),
    el('tbody',el('tr',cell('td','left',code('a|b')),cell('td','center',a('pass','https://example.test/')),cell('td','right','4')),
      el('tr',cell('td','left','empty'),cell('td','center'),cell('td','right')))),el('div','\nafter')]);
});

it('ends a table before the next block and leaves non-tables, fences and chat messages alone',()=>{
  const source='| Head | Other |\n| --- | --- |';
  expect(parseMessage(source+'\n# Next',true)).toEqual([el('table',el('thead',el('tr',cell('th','','Head'),cell('th','','Other')))),el('strong','Next')]);
  for(const literal of ['a | b\n---','a | b\n--- | --x','ordinary\n---','a \\| b\n---'])
    expect(parseMessage(literal,true)).toEqual([el('div',literal)]);
  expect(parseMessage('```\n'+source+'\n```',true)).toEqual([pre(source)]);
  expect(parseMessage(source)).toEqual([el('div',source)]);
});

const tableExample='| Label | Value |\n| --- | --- |\n| Eve | Wednesday |';
const realTable='Status | Count\n--- | ---:\nReady | 4';
const realTableBlock=el('table',el('thead',el('tr',cell('th','','Status'),cell('th','right','Count'))),
  el('tbody',el('tr',cell('td','','Ready'),cell('td','right','4'))));

it.each([
  ['four backticks','````','````'],
  ['tilde fence','~~~~md','~~~~'],
  ['indented backticks','  ```md','  ```'],
  ['deeply indented backticks','\t```md','    ```'],
  ['dotted info string','```file.md','```'],
] as const)('keeps a table example literal inside a preview fallback fence (%s)',(_case,open,close)=>{
  const body=`${open}\n${tableExample}`, example=`${body}\n${close}`;
  // On the base a bare, unindented triple marker begins a separate literal block.
  const literal=close==='```'?[el('div',body),el('div',close)]:[el('div',example)];
  expect(parseMessage(example,true)).toEqual(literal);
  expect(parseMessage(`${realTable}\n${example}\n${realTable}`,true)).toEqual([realTableBlock,...literal,realTableBlock]);
});

it('ignores shorter, different and info-bearing fallback closers until a matching bare marker',()=>{
  const unclosed=['````md',tableExample,'```',tableExample,'~~~~',tableExample,'```` note',tableExample].join('\n');
  expect(parseMessage(unclosed,true)).toEqual([el('div',unclosed)]);
  const closed=`${unclosed}\n\`\`\`\`\`\t`;
  expect(parseMessage(`${closed}\n${realTable}`,true)).toEqual([el('div',closed),realTableBlock]);
});

it('does not promote a fallback closer to a one-column table header',()=>{
  const example=`~~~\n${tableExample}\n~~~\n| --- |`;
  expect(parseMessage(example,true)).toEqual([el('div',example)]);
});

it('retains recognized fences in previews, where a bare triple marker closes the code block',()=>{
  const contents=`${tableExample}\n\`\`\`js\n> code`;
  expect(parseMessage(`\`\`\`md\n${contents}\n\`\`\`\t\n${realTable}`,true)).toEqual([pre(contents),realTableBlock]);
});

it.each([
  '```example on one line```',
  '````standalone example````',
  '````show ``` before closing```` with trailing prose',
])('leaves the shell block and result table intact after %s',example=>{
  const source=`${example}\n\n> Expected command\n\`\`\`sh\necho ready\n\`\`\`\n${realTable}`;
  const expected=[el('div',example+'\n'),el('blockquote','Expected command'),pre('echo ready'),realTableBlock];
  expect(parseMessage(example,true)).toEqual([el('div',example)]);
  expect(parseMessage(source,true)).toEqual(expected);
  expect(parseMessage(`${realTable}\n${source}`,true)).toEqual([realTableBlock,...expected]);
});

it('still protects a multiline fallback when its opener contains a nonmatching backtick run',()=>{
  for(const ticks of ['```','`````']) {
    const example=`\`\`\`\`note ${ticks} suffix\n${tableExample}\n\`\`\`\``;
    expect(parseMessage(`${example}\n${realTable}`,true)).toEqual([el('div',example),realTableBlock]);
  }
});

it('accepts a trailing edge pipe but leaves a deeply indented table as text',()=>{
  expect(parseMessage('Name |\n---\nitem',true)).toEqual([el('table',el('thead',el('tr',cell('th','','Name'))),
    el('tbody',el('tr',cell('td','','item'))))]);
  const indented='    Name | Size\n    --- | ---';
  expect(parseMessage(indented,true)).toEqual([el('div',indented)]);
});

it('stops at a thematic break rather than swallowing the following paragraph',()=>{
  const table='A | B\n--- | ---\nx | y';
  expect(parseMessage(table+'\n---\nFollowing',true)).toEqual([...parseMessage(table,true),el('div','---\nFollowing')]);
});

it('links explicit HTTP(S) targets and keeps surrounding punctuation',()=>{
  expect(parseMessage('(https://example.test/a_(b)). [checks](HTTP://example.test) `https://example.test`')).toEqual([el('div',
    '(',a('https://example.test/a_(b)','https://example.test/a_(b)'),'). ',a('checks','http://example.test/'),' ',code('https://example.test'))]);
  const bad='[x](javascript:literal) [x](data:text/plain,literal) [x](//example.test) [x](http:example.test) '
    +'[x](https://user@example.test) ![image](https://example.test/i) [x](https://example.test title) '
    +'[x](http://@example.test) [x](https:///no-host.test) [x](http://example.test\\path) [x](http://example.test/\u0001x) '
    +'[x](https://) [x](https://example.test/\u0085x) [](https://example.test) prehttps://example.test';
  expect(parseMessage(bad)).toEqual([el('div',bad)]);
});
