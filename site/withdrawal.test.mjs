import test from 'node:test';
import assert from 'node:assert/strict';
import worker from './worker.mjs';
test('withdrawn raw and historical run paths cannot fall back to retained storage',async()=>{
 const sha='a'.repeat(64),id='run-example-'+sha;
 const env={ASSETS:{fetch:async req=>req.url.endsWith('/_publication/withdrawn-runs.json')?Response.json({[sha]:{reason:'Discarded refresh'}}):assert.fail('Withdrawn run reached an asset fallback')},PUBLICATIONS:{get:async()=>assert.fail('Withdrawn run reached retained KV')}};
 for(const path of [`/api/v1/runs/${id}/raw.json`,`/api/v1/runs/${id}/measurements`,`/api/v1/benchmarks/${id}`,`/gateways/runs/${id}`]) {
  const r=await worker.fetch(new Request('https://onthebench.ai'+path),env);assert.equal(r.status,410,path);
 }
});
test('retained datasets, fields and releases that name a withdrawn run are refused or dropped',async()=>{
 const sha='b'.repeat(64),run='run-example-'+sha,ds='dataset-'+'c'.repeat(64),fid='field-'+'d'.repeat(64),okFid='field-'+'e'.repeat(64);
 const store={[`datasets/${ds}`]:JSON.stringify({measurements:[{run_id:run}]}),[`fields/${fid}`]:JSON.stringify({runs:[run]}),[`field-evidence/${fid}`]:JSON.stringify({measurements:[{run_id:run}]}),
  [`fields/${okFid}`]:JSON.stringify({runs:['run-ok-'+'f'.repeat(64)]}),'releases/a':JSON.stringify({field_id:fid}),'releases/b':JSON.stringify({field_id:okFid}),
  [`field-index/${fid}`]:JSON.stringify({field_id:fid}),[`field-index/${okFid}`]:JSON.stringify({field_id:okFid})};
 const env={ASSETS:{fetch:async req=>{const u=new URL(req.url).pathname;
   if(u==='/_publication/withdrawn-runs.json')return Response.json({[sha]:{reason:'Discarded refresh'}});
   if(u==='/_publication/history/fields.json')return Response.json([]);
   return new Response(null,{status:404});}},
  PUBLICATIONS:{get:async k=>store[k]??null,list:async({prefix})=>({keys:Object.keys(store).filter(k=>k.startsWith(prefix)).map(name=>({name})),list_complete:true})}};
 const get=p=>worker.fetch(new Request('https://onthebench.ai'+p),env);
 assert.equal((await get(`/api/v1/benchmarks/${ds}`)).status,410);
 assert.equal((await get(`/api/v1/fields/${fid}`)).status,410);
 assert.equal((await get(`/api/v1/fields/${fid}/rankings`)).status,410);
 assert.deepEqual((await (await get('/api/v1/releases')).json()).releases.map(r=>r.field_id),[okFid]);
 assert.deepEqual((await (await get('/api/v1/fields')).json()).fields.map(f=>f.field_id),[okFid]);
});
test('a field in the current publication that names a withdrawn run has no rankings either',async()=>{
 const sha='b'.repeat(64),fid='field-'+'d'.repeat(64);
 const files={'/_publication/withdrawn-runs.json':{[sha]:{reason:'Discarded refresh'}},'/_publication/history/fields.json':[{field_id:fid}],
  [`/_publication/history/fields/${fid}.json`]:{measurements:[{run_id:'run-example-'+sha,test:{},metrics:{added_latency_p99_us:{value:1}}}]}};
 const env={ASSETS:{fetch:async req=>{const f=files[new URL(req.url).pathname];return f?Response.json(f):new Response(null,{status:404});}}};
 assert.equal((await worker.fetch(new Request(`https://onthebench.ai/api/v1/fields/${fid}/rankings`),env)).status,410);
});

// THE PUBLISHED HISTORY IS THE AUGUST 2026 FIELD AND THE CURRENT FIELD. Every other retained run (the July and
// early-August engine development runs and every November engine-development run) is withdrawn by hash, and
// the raw files stay in Git. The current-field runs are not listed anywhere: whatever lands on the active
// engine after the field started is published, so this check does not pin which of them exist yet.
import {readFileSync,readdirSync,existsSync} from 'node:fs';
import {createHash} from 'node:crypto';
import {gunzipSync} from 'node:zlib';
import {join,dirname} from 'node:path';
import {fileURLToPath} from 'node:url';
import {fileAssets} from './serve.mjs';
const ROOT=join(dirname(fileURLToPath(import.meta.url)),'..');
const withdrawnRuns=JSON.parse(readFileSync(join(ROOT,'results/withdrawn-runs.json'),'utf8')).runs;
const active=JSON.parse(readFileSync(join(ROOT,'results/active-field.json'),'utf8'));
const rankBaseline=JSON.parse(readFileSync(join(ROOT,'results/rank-baseline.json'),'utf8'));
const august=JSON.parse(gunzipSync(readFileSync(join(ROOT,'results/baselines',rankBaseline.baseline,'collection.json.gz'))));
const augustShas=new Set(august.measurements.map(m=>m.run_id.slice(-64)));
const archivedSpecPath=join(ROOT,'gateways/archived.json');
const archivedShas=new Set(existsSync(archivedSpecPath)
 ? JSON.parse(readFileSync(archivedSpecPath,'utf8')).gateways.map(g=>createHash('sha256').update(readFileSync(join(ROOT,'results/snapshots',g.snapshot_file))).digest('hex'))
 : []);
const isCurrentField=s=>s.rig?.engine?.commit===active.engine_commit && Date.parse(s.measured_at)>=Date.parse(active.started_at);
test('withdrawal list keeps exactly the August 2026 field, archived final runs, and the current field',()=>{
 assert.equal(augustShas.size,15);
 for(const sha of augustShas) assert.equal(withdrawnRuns[sha],undefined,`August run ${sha} must stay published`);
 for(const sha of archivedShas) assert.equal(withdrawnRuns[sha],undefined,`Archived final run ${sha} must stay published`);
 const dir=join(ROOT,'results/snapshots');let intermediate=0;
 for(const f of readdirSync(dir).filter(f=>f.endsWith('.json'))){
  const bytes=readFileSync(join(dir,f)),sha=createHash('sha256').update(bytes).digest('hex'),snap=JSON.parse(bytes);
  if(augustShas.has(sha)||archivedShas.has(sha)||isCurrentField(snap)) { assert.equal(withdrawnRuns[sha],undefined,f); continue; }
  assert.ok(withdrawnRuns[sha],`${f} is neither the August field, an archived final run, nor the current field and must be withdrawn`);
  assert.equal(withdrawnRuns[sha].gateway,snap.gateway,f);
  if(snap.measured_at>='2026-11') { intermediate++; assert.match(withdrawnRuns[sha].reason,/Engine development run \(November 2026\)|Halted provisional field|Discarded refresh|Superseded field/,f); }
 }
 assert.ok(intermediate>=40,`expected the November engine-development runs to be withdrawn, found ${intermediate}`);
});
const artifact=process.env.OTB_TEST_ARTIFACT;
test('built history lists only the August 2026 run and current-field runs, one row per run',{skip:!artifact},async()=>{
 const env={ASSETS:fileAssets(artifact)};
 const get=async p=>worker.fetch(new Request('https://onthebench.ai'+p),env);
 const runs=JSON.parse(readFileSync(join(artifact,'_publication/runs.json'),'utf8'));
 const byFamily=new Map();
 for(const r of runs){
  assert.ok(r.sha256 && !withdrawnRuns[r.sha256],`withdrawn run ${r.id} is still published`);
  assert.notEqual(r.disposition,'metadata_only',`metadata-only development record ${r.id} is still published`);
  const isAugust=augustShas.has(r.sha256), isArchived=archivedShas.has(r.sha256), isCurrent=r.engine===active.engine_commit && Date.parse(r.measured_at)>=Date.parse(active.started_at);
  assert.ok(isAugust||isArchived||isCurrent,`${r.id} measured ${r.measured_at} is neither August, archived final run, nor current field`);
  (byFamily.get(r.gateway_family)||byFamily.set(r.gateway_family,[]).get(r.gateway_family)).push(isAugust?'august':isCurrent?'current':'archived');
 }
 for(const [family,kinds] of byFamily){
  // An entrant that joined after August 2026 has no August run; every family still publishes at least one.
  assert.ok(kinds.filter(k=>k==='august').length<=1,family);
  assert.ok(kinds.filter(k=>k==='current'||k==='archived').length<=1,family);
  assert.ok(kinds.length>=1,family);
  const page=await (await get(`/api/v1/history?family=${family}`)).json();
  assert.equal(page.total,kinds.length,family);
  assert.equal(new Set(page.points.map(p=>p.run_id)).size,page.points.length,family);
  const html=await (await get(`/gateways/${family}/history`)).text();
  assert.equal((html.match(/>Run evidence</g)||[]).length,kinds.length,family);
  assert.doesNotMatch(html,/Catalog <code>catalog-/,family);
  if(kinds.length===2) { assert.ok(page.summary?.to && page.summary.engine_changed,family); assert.match(html,/Aug 2026 → (Nov|Dec) 2026/,family); assert.match(html,/engine changed between these runs/i,family); }
 }
 const fields=await (await get('/api/v1/fields')).json();
 assert.deepEqual(fields.fields.map(f=>f.name).sort(),[rankBaseline.baseline,'Current field'].sort());
 for(const page of ['/','/gateways/performance','/gateways/kong/history']){
  const html=await (await get(page)).text(), footer=html.indexOf('<footer'), res=html.indexOf('publication-resources');
  assert.ok(footer>0 && res>footer && res<html.indexOf('</footer>'),`${page}: data links belong in the site footer`);
 }
 // The board embeds the August rows the rank-movement marker reads.
 const data=JSON.parse(readFileSync(join(artifact,'data.json'),'utf8'));
 assert.equal(Object.keys(data.rank_baseline.gateways).length,15);
 assert.equal(data.rank_baseline.label,rankBaseline.label);
});
test('a retained catalog from before the withdrawal no longer lists withdrawn runs',async()=>{
 const sha='9'.repeat(64),okSha='8'.repeat(64),cat='catalog-'+'7'.repeat(64);
 const catalog={catalog_id:cat,projector:'p',shards:{},runs:[{id:`run-kong-${sha}`,gateway_id:'kong',gateway_family:'kong',measured_at:'2026-11-09T05:55:36Z',evidence_available:true},{id:`run-kong-${okSha}`,gateway_id:'kong',gateway_family:'kong',measured_at:'2026-08-03T22:17:28Z',evidence_available:true}]};
 const env={ASSETS:{fetch:async req=>{const u=new URL(req.url).pathname;
   if(u==='/_publication/withdrawn-runs.json')return Response.json({[sha]:{reason:'Engine development run'}});
   if(u==='/_publication/history/catalog.json')return Response.json({catalog_id:'catalog-'+'6'.repeat(64),runs:[{id:`run-kong-${okSha}`,gateway_family:'kong'}]});
   return new Response(null,{status:404});}},
  PUBLICATIONS:{get:async k=>k===`history/catalogs/${cat}`?JSON.stringify(catalog):null}};
 const page=await (await worker.fetch(new Request(`https://onthebench.ai/api/v1/history?family=kong&catalog=${cat}`),env)).json();
 assert.deepEqual(page.points.map(p=>p.run_id),[`run-kong-${okSha}`]);
});

// A small publication served from memory: every path not listed is a 404, as the ASSETS binding answers.
const record=(gateway,sha,at,value,definition='added latency')=>({gateway_id:gateway,run_id:`run-${gateway}-${sha}`,measurement_id:`run-${gateway}-${sha}:openai:openai`,measured_at:at,gateway_build:null,status:{state:'served'},provenance:{raw_result_url:'https://example.test/raw',run_url:null},
 test:{ingress_protocol:'openai',upstream_protocol:'openai',hardware:'m7g',architecture:'arm64',harness_commit:'same',harness_dirty:false,mock_sha256:'mock',configuration_sha256:'config',qualification:{outcome:'pass'},definition_ids:{}},
 metrics:{added_latency_p99_us:{value,state:'valid',section:'perf',definition_id:'d1'}},frontier:[]});
const assets=files=>({fetch:async req=>{const path=new URL(req.url).pathname;if(!(path in files))return new Response(null,{status:404});const v=files[path];return v instanceof Response?v.clone():typeof v==='string'?new Response(v):Response.json(v);}});
const call=(env,path,options)=>worker.fetch(new Request('https://onthebench.ai'+path,options),env);
const quiet=async run=>{const original=console.error;console.error=()=>{};try{return await run();}finally{console.error=original;}};
test('an archived catalog revision never exposes a withdrawn run through its shards',async()=>{
 const gone='9'.repeat(64),older='8'.repeat(64),kept='7'.repeat(64),cat='catalog-'+'5'.repeat(64);
 const rows=[[older,'2026-08-01T00:00:00Z',100],[gone,'2026-08-10T00:00:00Z',50],[kept,'2026-08-20T00:00:00Z',90]];
 const run=([sha,at])=>({id:`run-kong-${sha}`,gateway_id:'kong',gateway_family:'kong',measured_at:at,evidence_available:true,disposition:'recorded'});
 const placement=([sha])=>({run_id:`run-kong-${sha}`,metric:'added_latency_p99_us',bound:null,rank:1,eligible:2,rostered:2,field_id:'field-x',field_label:'x'});
 const shards={'families/kong/openai--openai':'history/shards/a','placements/kong/openai--openai':'history/shards/b','families/kong/anthropic--openai':'history/shards/c'};
 const store={[`history/catalogs/${cat}`]:JSON.stringify({catalog_id:cat,projector:'p',shards,runs:rows.map(run)}),
  'history/shards/a':JSON.stringify({definitions:{d1:'added latency'},measurements:rows.map(([sha,at,v])=>record('kong',sha,at,v))}),
  'history/shards/b':JSON.stringify(rows.map(placement)),'history/shards/c':JSON.stringify({definitions:{},measurements:[]})};
 const env={ASSETS:assets({'/_publication/withdrawn-runs.json':{[gone]:{reason:'Discarded refresh'}},'/_publication/history/catalog.json':{catalog_id:'catalog-'+'6'.repeat(64),runs:[]}}),PUBLICATIONS:{get:async k=>store[k]??null}};
 for(const query of ['','&ingress=anthropic']) {
  const response=await call(env,`/api/v1/history?family=kong&catalog=${cat}${query}`), body=await response.text();
  assert.equal(response.status,200,body);
  assert.ok(!body.includes(gone),`withdrawn run named under ${query||'the default pair'}`);
 }
 const page=await (await call(env,`/api/v1/history?family=kong&catalog=${cat}`)).json();
 assert.equal(page.points.find(p=>p.run_id.endsWith(kept)).trend.previous_run_id,`run-kong-${older}`,'the trend skips the withdrawn predecessor');
 assert.equal((await call(env,`/api/v1/history?family=kong&catalog=${cat}&a=run-kong-${gone}&b=run-kong-${kept}`)).status,400);
 assert.equal((await call(env,`/api/v1/history?family=kong&catalog=${cat}&a=run-kong-${older}&b=run-kong-${kept}`)).status,200);
});
test('an unreadable withdrawal list refuses the run instead of serving it; an absent one withdraws nothing',async()=>{
 const id='run-example-'+'a'.repeat(64), stored={ds:'dataset-'+'c'.repeat(64)};
 const PUBLICATIONS={get:async()=>JSON.stringify({measurements:[]})};
 const files={[`/api/v1/runs/${id}/raw.json.gz`]:'raw'};
 const failing={ASSETS:assets({...files,'/_publication/withdrawn-runs.json':new Response('unavailable',{status:503})}),PUBLICATIONS};
 for(const path of [`/api/v1/runs/${id}/raw.json`,`/api/v1/benchmarks/${stored.ds}`]) {
  const response=await quiet(()=>call(failing,path));
  assert.equal(response.status,500,path);assert.equal(response.headers.get('Cache-Control'),'no-store');
 }
 for(const path of [`/api/v1/runs/${id}/raw.json`,`/api/v1/benchmarks/${stored.ds}`]) assert.equal((await call({ASSETS:assets(files),PUBLICATIONS},path)).status,200,path);
});
test('a request that never finishes reading an asset does not block the next one',async()=>{
 const runs=[{id:'run-kong-'+'1'.repeat(64),gateway_id:'kong',gateway_family:'kong'}];
 let stalled=true;
 const env={ASSETS:{fetch:async()=>stalled?new Promise(()=>{}):Response.json(runs)}};
 call(env,'/api/v1/runs');
 await new Promise(resolve=>setTimeout(resolve,5));
 stalled=false;
 const response=await Promise.race([call(env,'/api/v1/runs'),new Promise(resolve=>setTimeout(resolve,500,null))]);
 assert.ok(response,'the second request waited on the first one');
 assert.equal((await response.json()).total,1);
});
test('releases read a retained dataset only to look for a withdrawn run, and once per dataset',async()=>{
 const sha='b'.repeat(64),ds='dataset-'+'c'.repeat(64),fid='field-'+'d'.repeat(64);
 const store={'releases/a':JSON.stringify({field_id:fid,dataset_id:ds,published_at:'1'}),'releases/b':JSON.stringify({field_id:fid,dataset_id:ds,published_at:'2'}),[`fields/${fid}`]:'{}',[`field-evidence/${fid}`]:'{}',[`datasets/${ds}`]:'{}'};
 const listed=async withdrawn=>{const reads=[];
  const env={ASSETS:assets({'/_publication/withdrawn-runs.json':withdrawn}),PUBLICATIONS:{get:async k=>{reads.push(k);return store[k]??null;},list:async()=>({keys:[{name:'releases/a'},{name:'releases/b'}],list_complete:true})}};
  assert.equal((await (await call(env,'/api/v1/releases')).json()).releases.length,2);
  return reads.filter(k=>!k.startsWith('releases/')).sort();};
 assert.deepEqual(await listed({}),[]);
 assert.deepEqual(await listed({[sha]:{reason:'x'}}),[`datasets/${ds}`,`field-evidence/${fid}`,`fields/${fid}`]);
});
