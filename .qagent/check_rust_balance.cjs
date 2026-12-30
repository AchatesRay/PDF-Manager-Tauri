const fs = require('fs');
const files = [
 'src-tauri/src/commands/index.rs',
 'src-tauri/src/commands/ocr.rs',
 'src-tauri/src/services/pdf_service.rs',
 'src-tauri/src/services/native_text.rs',
 'src-tauri/src/services/contract_roles.rs',
 'src-tauri/src/services/page_selector.rs',
 'src-tauri/src/services/toc_parser.rs',
 'src-tauri/src/services/structure_builder.rs',
 'src-tauri/src/services/chunk_service.rs',
 'src-tauri/src/services/query_expander.rs',
 'src-tauri/src/services/index_job.rs',
 'src-tauri/src/models/indexing.rs',
 'src-tauri/src/db/schema.rs',
 'src-tauri/src/db/tests.rs',
 'src-tauri/src/lib.rs',
 'src-tauri/src/services/memory_monitor.rs',
];
for (const f of files) {
  const s = fs.readFileSync(f, 'utf8');
  let stack = [];
  let i = 0;
  const pairs = {')':'(', ']':'[', '}':'{'};
  let line = 1;
  let ok = true;
  while (i < s.length) {
    const c = s[i];
    if (c === '\n') { line++; i++; continue; }
    if (c === '/' && s[i+1] === '/') { while (i < s.length && s[i] !== '\n') i++; continue; }
    if (c === '/' && s[i+1] === '*') {
      let depth = 1; i += 2;
      while (i < s.length && depth > 0) {
        if (s[i] === '\n') line++;
        if (s[i] === '/' && s[i+1] === '*') { depth++; i += 2; }
        else if (s[i] === '*' && s[i+1] === '/') { depth--; i += 2; }
        else i++;
      }
      continue;
    }
    if (c === '"') {
      i++;
      while (i < s.length) {
        if (s[i] === '\\') { i += 2; continue; }
        if (s[i] === '"') { i++; break; }
        if (s[i] === '\n') line++;
        i++;
      }
      continue;
    }
    if (c === "'") {
      // char literal or lifetime
      const m = s.slice(i).match(/^'(?:\\.|[^'\\])'/);
      if (m) { i += m[0].length; continue; }
      i++; continue;
    }
    if (c === 'r' && (s[i+1] === '"' || (s[i+1] === '#' && s.slice(i+2).match(/^#*"/)))) {
      let j = i+1, hashes = 0;
      while (s[j] === '#') { hashes++; j++; }
      if (s[j] === '"') {
        j++;
        const endToken = '"' + '#'.repeat(hashes);
        const end = s.indexOf(endToken, j);
        if (end < 0) break;
        for (let k=i;k<end;k++) if (s[k]==='\n') line++;
        i = end + endToken.length; continue;
      }
    }
    if ('([{'.includes(c)) stack.push({c,line});
    else if (')]}'.includes(c)) {
      const top = stack.pop();
      if (!top || top.c !== pairs[c]) { console.log(`${f}:${line}: unmatched ${c}`); ok=false; break; }
    }
    i++;
  }
  if (ok && stack.length) { console.log(`${f}: unclosed ${stack.map(x=>x.c+'@'+x.line).slice(-5).join(',')}`); ok=false; }
  if (ok) console.log(`OK ${f}`);
}

