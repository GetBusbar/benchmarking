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
 for(const key of Object.keys(withdrawnRuns)) assert.match(key,/^[a-f0-9]{64}$/,'the worker looks withdrawals up as SHA-256 hashes');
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
// "Dec 2026", from "Sun, 27 Dec 2026 20:05:00 GMT".
const month=at=>new Date(at).toUTCString().slice(8,16);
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
  const latest=runs.filter(r=>r.gateway_family===family).map(r=>r.measured_at).sort().at(-1);
  if(kinds.length===2) { assert.ok(page.summary?.to && page.summary.engine_changed,family); assert.ok(html.includes(`Aug 2026 → ${month(latest)}`),family); assert.match(html,/engine changed between these runs/i,family); }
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
test('no spelling of a path reaches the private build inputs',async()=>{
 const files={'/_publication/withdrawn-runs.json':{},'/_publication/records.json':{private:true},'/_publication/template.html':'private','/gateways/kong.html':'page','/data.json':{}};
 // Resolves as an asset store may: dot segments, control characters and doubled slashes are gone by the time it looks.
 const env={ASSETS:{fetch:async req=>{const path=decodeURIComponent(new URL(req.url).pathname).replace(/\/{2,}/g,'/');return path in files?new Response('private'):new Response(null,{status:404});}}};
 for(const path of ['/_publication/records.json','/%5fpublication/records.json','/x/..%2f_publication/records.json','/x/..%2f_publication/withdrawn-runs.json','/..%2f_publication/template.html','/x%2f..%2f_publication/records.json',
  '/x/%2e%2e%2f_publication/records.json','/.%2f_publication/records.json','/x/..%2f..%2f_publication/template','/%255fpublication/records.json','/%25%35%66publication/records.json','//_publication/records.json','/_pub%0alication/records.json','/_publication%09/records.json','/_publi%0dcation/template'])
  assert.equal((await call(env,path)).status,404,path);
 for(const path of ['/gateways/kong','/data.json']) assert.equal((await call(env,path)).status,200,path);
});
test('a withdrawn hash is found wherever it sits in a stored document, and only there',async()=>{
 const gone='0123456789abcdef'.repeat(4), other='f'.repeat(64), ds='dataset-'+'c'.repeat(64);
 const status=async(text,shas)=>(await call({ASSETS:assets({'/_publication/withdrawn-runs.json':Object.fromEntries(shas.map(sha=>[sha,{reason:'x'}]))}),PUBLICATIONS:{get:async()=>text}},`/api/v1/benchmarks/${ds}`)).status;
 const shift=n=>gone.slice(n)+'0'.repeat(n);
 for(const text of [`run-kong-${gone}`,`run-cafe-${gone}/raw`,`cafe${gone}`,`${gone}beef`,`${'a'.repeat(70)}${gone}${'b'.repeat(3)}`,`${gone}${gone}`,`${other} ${gone}`,shift(1)+gone,'',other,gone.slice(1),gone.toUpperCase(),`${gone.slice(0,63)}g${gone}`,`${gone.slice(0,40)} ${gone.slice(40)}`,shift(5),'f'.repeat(63)+'0'])
  for(const shas of [[gone],[other,gone],[]]) assert.equal(await status(text,shas),shas.some(sha=>text.includes(sha))?410:200,`${text} / ${shas.length}`);
});
test('the withdrawal check costs one pass over a document, however long the list is',async()=>{
 const hashes=Array.from({length:570},(_,i)=>createHash('sha256').update(`withdrawn ${i}`).digest('hex'));
 const text=JSON.stringify(Array.from({length:60000},(_,i)=>({run_id:`run-kong-${createHash('sha256').update(String(i)).digest('hex')}`,value:i})));
 const cost=async shas=>{const env={ASSETS:assets({'/_publication/withdrawn-runs.json':Object.fromEntries(shas.map(sha=>[sha,{}]))}),PUBLICATIONS:{get:async()=>text}};
  const start=process.cpuUsage();assert.equal((await call(env,'/api/v1/benchmarks/dataset-'+'c'.repeat(64))).status,200);const {user,system}=process.cpuUsage(start);return user+system;};
 await cost(hashes);
 // 570 separate searches cost hundreds of times one; the allowance is far from both.
 const one=Math.min(await cost(hashes.slice(0,1)),await cost(hashes.slice(0,1))), all=Math.min(await cost(hashes),await cost(hashes));
 assert.ok(all<one*6+50000,`570 hashes took ${all} us, one took ${one} us`);
});
test('an API query refuses an empty value and an unknown cursor; a page form may leave a field blank',async()=>{
 const run={id:'run-kong-'+'1'.repeat(64),gateway_id:'kong',gateway_family:'kong',measured_at:'2026-08-01T00:00:00Z',evidence_available:true}, fid='field-'+'d'.repeat(64);
 const files={'/_publication/withdrawn-runs.json':{},'/_publication/history/catalog.json':{catalog_id:'catalog-'+'6'.repeat(64),runs:[run]},'/_publication/history/families/kong/openai--openai.json':{measurements:[],definitions:{}},'/_publication/history/placements/kong/openai--openai.json':[],
  '/_publication/history/fields.json':[{field_id:fid}],[`/_publication/history/fields/${fid}.json`]:{measurements:[]},'/_publication/records.json':{gateways:[{id:'kong',name:'Kong'}]},'/_publication/template.html':readFileSync(join(ROOT,'site/index.html'),'utf8')};
 let down=false;
 const env={ASSETS:assets(files),PUBLICATIONS:{get:async()=>null,list:async({cursor})=>{if(down||cursor==='garbage')throw new Error('KV list failed');return {keys:[],list_complete:true};}}};
 for(const path of ['/api/v1/history?family=kong&metric=','/api/v1/history?family=kong&ingress=','/api/v1/history?family=kong&from=',`/api/v1/fields/${fid}/rankings?metric=`,`/api/v1/fields/${fid}/rankings?egress=`,'/api/v1/releases?cursor=','/api/v1/fields?cursor=','/api/v1/releases?cursor=garbage','/api/v1/fields?cursor=garbage'])
  assert.equal((await quiet(()=>call(env,path))).status,400,path);
 for(const path of ['/api/v1/history?family=kong',`/api/v1/fields/${fid}/rankings`,'/api/v1/releases?cursor=next','/api/v1/fields','/gateways/kong/history?ingress=openai&metric=&from=&to='])
  assert.equal((await quiet(()=>call(env,path))).status,200,path);
 down=true;
 assert.equal((await quiet(()=>call(env,'/api/v1/releases?cursor=next'))).status,500,'a store that is down is not the reader\'s mistake');
});
