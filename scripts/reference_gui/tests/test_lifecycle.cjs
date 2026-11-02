"use strict";
// Runs the actual app renderer with a small DOM surface, without a browser.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

class Element {
  constructor(tag="div") {
    this.tagName=tag; this.children=[]; this.dataset={}; this.listeners={};
    this.className=""; this.textContent=""; this.hidden=false; this.disabled=false;
    this.value=""; this.classList={toggle:()=>{}};
  }
  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.children=[...children]; this.textContent=""; }
  addEventListener(type, handler) { this.listeners[type]=handler; }
  querySelectorAll(selector) { return selector==="button" ? this.children.filter(e=>e.tagName==="button") : []; }
  setAttribute() {}
  close() {}
  showModal() {}
}
function content(element) {
  return [element.textContent,...element.children.map(content)].join(" ");
}
async function app(listing=null) {
  const elements=new Map(); const calls=[];
  const document={
    getElementById(id) { if(!elements.has(id))elements.set(id,new Element());return elements.get(id); },
    createElement(tag) { return new Element(tag); },
    querySelectorAll() { return []; }
  };
  const context=vm.createContext({document,location:{pathname:"/s/test-session/"},console,
    setTimeout,Intl,Date,fetch:async(url,options)=>{
      calls.push({url,options});
      if(url.endsWith("api/session"))return {ok:true,json:async()=>({project:"/fixture/project",store:"/fixture/store",binaries:{}})};
      assert.ok(listing,"restricted selection must not issue any command");
      if(options.method==="POST"){
        assert.equal(JSON.parse(options.body).action,"workspaces");
        return {ok:true,json:async()=>({id:"partial-registry"})};
      }
      return {ok:true,json:async()=>({jobs:[{id:"partial-registry",action:"workspaces",state:"cannot_tell",finished:1,
        started:0,exit_code:3,result:listing,stdout:JSON.stringify(listing),stderr:"",argv:["ckpt","ws","list"],cwd:"/fixture/project"}]})};
    }});
  vm.runInContext(fs.readFileSync(path.join(__dirname,"../static/app.js"),"utf8"),context);
  await new Promise(resolve=>setImmediate(resolve));
  return {context,elements,calls,select:async row=>{
    context.fixtureRow=row;
    await vm.runInContext("selectTree(fixtureRow)",context);
  }};
}

// Fields match registry::Record/ReclaimInfo::to_json and the linked
// coordinator's preservation record. Common checkpoint is in the journal,
// not in this registry document; tests must not manufacture it.
const checkpoint="a".repeat(64);
function row(state, backend="adopted") {
  return {schema:1,workspace_id:"ws-0123456789abcdef",name:"retained-agent",
    path:"/original/agent",backend,state,health:"missing",rescue_head:"broker-op-worktree",
    reclaim:{op:"op",phase:state==="preserved"?"preserved":"intent",trash_path:"/protected/op",
      rescue_checkpoint:checkpoint,started_at:"2026-10-25T20:00:00Z",reclaimed_at:null,
      note:"terminal preservation; original archive pins retained indefinitely; physical artifacts unchanged; no removal or freed-space claim"}};
}

test("nonready registry rows render lifecycle metadata and disable save/status/history commands",async()=>{
  for(const state of ["preserved","reclaiming","reclaimed","damaged"]) {
    const ui=await app(); const record=row(state);
    await ui.select(record);
    for(const id of ["save-open","status-refresh","history-refresh"])
      assert.equal(ui.elements.get(id).disabled,true,`${state}: ${id}`);
    const actual=content(ui.elements.get("status"));
    assert.ok(actual.includes(state));
    assert.ok(actual.includes(record.reclaim.note));
    assert.ok(actual.includes("/protected/op"));
    assert.ok(actual.includes("broker-op-worktree"));
    assert.ok(actual.includes(checkpoint));
    assert.equal(ui.calls.length,1,"selection must only use already-read registry facts");
    await vm.runInContext("refreshStatus(); refreshHistory()",ui.context);
    assert.equal(ui.calls.length,1,"disabled action handlers must not issue commands either");
  }
});

test("ordinary original rescue exposes exact immutable ID and explicit file-only recovery scope",async()=>{
  const ui=await app(); await ui.select(row("reclaiming"));
  const history=ui.elements.get("history");
  const button=history.children.find(e=>e.tagName==="button");
  assert.ok(button,"actual recorded rescue must be selectable");
  button.listeners.click();
  assert.equal(ui.elements.get("recover-panel").hidden,false);
  assert.equal(ui.elements.get("recover-id").textContent,checkpoint);
  assert.match(ui.elements.get("recovery-scope").textContent,/does not reconstruct.*Git/);
});

test("linked preservation keeps common checkpoint unknown and directs to journal/bundle workflow",async()=>{
  const ui=await app(); await ui.select(row("preserved","broker-linked-prototype"));
  const history=ui.elements.get("history"); const actual=content(history);
  assert.ok(actual.includes(checkpoint));
  assert.match(actual,/does not include the common Git checkpoint/);
  assert.match(actual,/linked_transaction status \/absolute\/request.json/);
  assert.match(actual,/independent linked bundle recovery/);
  assert.match(actual,/linked_archive_recover bundle --store STORE/);
  assert.match(actual,/build them from tag archive\/prototypes-2026-11-02/);
  assert.match(actual,/archive\/prototypes-2026-11-02: docs\/MANAGED-WORKFLOW.md/);
  assert.equal(history.children.some(e=>e.tagName==="button"),false,"ordinary recovery must not masquerade as linked Git recovery");
  assert.equal(ui.elements.get("recover-panel").hidden,true);
  assert.equal(ui.calls.length,1);
});

test("damaged entries display actual file/reason and do not infer a checkpoint",async()=>{
  const ui=await app(); await ui.select({name:"Damaged registry entry",state:"damaged",health:"unreadable",
    damage:{file:"workspaces/ws-damaged.json",reason:"invalid registry JSON"}});
  const actual=content(ui.elements.get("status"));
  assert.ok(actual.includes("workspaces/ws-damaged.json"));
  assert.ok(actual.includes("invalid registry JSON"));
  assert.match(content(ui.elements.get("history")),/No immutable rescue checkpoint is recorded/);
  assert.equal(ui.elements.get("history").children.some(e=>e.tagName==="button"),false);
  assert.equal(ui.calls.length,1);
});

test("ready healthy ordinary workspaces keep save/status/history available",async()=>{
  const ui=await app(); ui.context.fixtureRow={...row("ready"),health:"ok",reclaim:null};
  vm.runInContext("state.selected=fixtureRow; controls()",ui.context);
  for(const id of ["save-open","status-refresh","history-refresh"])
    assert.equal(ui.elements.get(id).disabled,false,id);
});


test("partial registry listing keeps readable rows and exposes damaged record details",async()=>{
  const damage={file:"workspaces/ws-broken.json",reason:"invalid registry JSON"};
  const ui=await app({workspaces:[{...row("ready"),health:"ok",reclaim:null}],damaged:[damage]});
  const rows=await vm.runInContext("refreshTrees()",ui.context);
  assert.equal(rows.length,3,"project, readable workspace and damaged entry must remain available");
  const damaged=rows.find(row=>row.state==="damaged");
  assert.ok(damaged);
  assert.ok(content(ui.elements.get("trees")).includes("retained-agent"));
  await ui.select(damaged);
  assert.ok(content(ui.elements.get("status")).includes(damage.file));
  assert.ok(content(ui.elements.get("status")).includes(damage.reason));
  assert.equal(ui.calls.length,3,"selecting the damaged row must not invoke a file walk or head history");
  assert.equal(ui.elements.get("save-open").disabled,true);
});

test("status names actual policy exclusions, protected metadata and unreadable paths",async()=>{
  const ui=await app();
  ui.context.fixtureStatus={saved:{state:"cannot_tell",reason:"unreadable file"},
    policy:{file:"/fixture/tree/.ckptignore",patterns:2,inherited:false,warning:"Tree policy overrides project policy"},
    protected:{count:2,paths:[".git",".checkpoint-workspace"]},mounts:{count:1,paths:["mounted-cache"]},
    classes:{ignored:{files:2,bytes:30,largest:[{path:"build/"}]},cannot_tell:{paths:[{path:"private.txt",code:"fs/permission"}]}}};
  vm.runInContext("renderStatus(fixtureStatus)",ui.context);
  const actual=content(ui.elements.get("status"));
  for(const text of [".git",".checkpoint-workspace","mounted-cache","build/","private.txt","fs/permission"])
    assert.ok(actual.includes(text),text);
  assert.match(ui.elements.get("policy").textContent,/2 patterns/);
  assert.match(ui.elements.get("policy").textContent,/Tree policy overrides/);
  assert.match(ui.elements.get("policy").textContent,/\.gitignore does not control/);
});

test("successful and unchanged saves retain reported capture notices",async()=>{
  for(const unchanged of [false,true]) {
    const ui=await app();
    ui.context.fixtureSave={checkpoint_id:checkpoint,unchanged,notices:[{code:"files/special-files-skipped",rows:[{path:"agent.sock",kind:"socket"}]}]};
    vm.runInContext("showSaveResult(fixtureSave)",ui.context);
    assert.match(content(ui.elements.get("status")),/files\/special-files-skipped.*agent.sock.*socket/);
    assert.match(ui.elements.get("notice").textContent,/Capture notices were reported/);
    assert.equal(ui.elements.get("notice").className,"notice error");
  }
});

test("post-save status uncertainty remains visible after successful history refresh",async()=>{
  const ui=await app();
  ui.context.fixtureSave={checkpoint_id:checkpoint,unchanged:false,notices:[]};
  vm.runInContext('notice("Read checkpoint history completed.","success"); showSaveResult(fixtureSave,{verdict:"cannot_tell"})',ui.context);
  assert.match(ui.elements.get("notice").textContent,/Some current files could not be checked/);
  assert.equal(ui.elements.get("notice").className,"notice error");
});
