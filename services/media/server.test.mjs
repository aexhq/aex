import assert from 'node:assert/strict';
import test from 'node:test';
import { once } from 'node:events';
import { createServer, request } from 'node:http';
import { setImmediate as yieldIO } from 'node:timers/promises';
import { bounded, mediaServer } from './server.mjs';

const token='media-test-authority-0000000000000000';
test('PDF service admits only owned attachment destinations and expires opaque page capabilities',async t=>{
  let timestamp=1000,calls=0;
  const server=mediaServer({token,attachmentOrigin:'https://api.example',publicOrigin:'http://127.0.0.1:8086',now:()=>timestamp,
    fetcher:async(url,options)=>{calls++;assert.equal(url.origin,'https://api.example');assert.equal(options.redirect,'error');return new Response('%PDF-example', {headers:{'content-type':'application/pdf'}});},
    render:async(bytes,uid,signal)=>{assert.equal(bytes.toString(),'%PDF-example');assert.ok(uid>=11010 && uid<=11013);assert.ok(signal);return [Buffer.from('page-one'),Buffer.from('page-two')];}});
  server.listen(0,'127.0.0.1');await once(server,'listening');t.after(()=>new Promise(resolve=>server.close(resolve)));
  const base=`http://127.0.0.1:${server.address().port}`;
  const post=(url,authorized=true)=>fetch(`${base}/render`,{method:'POST',headers:{...(authorized?{authorization:`Bearer ${token}`}:{})},body:JSON.stringify({tenant:'a',session:'s',url})});
  const source='https://api.example/v1/attachments/att_abcd/content?token=read_abcd';
  assert.equal((await post(source,false)).status,401);
  for(const url of ['http://127.0.0.1/admin','https://api.example@evil.example/v1/attachments/att_abcd/content?token=read_abcd',source+'&other=1',source+'#fragment'])assert.equal((await post(url)).status,400);
  assert.equal(calls,0);
  const response=await post(source);assert.equal(response.status,200);const pages=await response.json();assert.equal(pages.length,2);
  const page=new URL(pages[0].url).pathname;
  assert.equal(await (await fetch(base+page)).text(),'page-one');
  timestamp+=900001;assert.equal((await fetch(base+page)).status,404);
});

test('PDF download limits and parser failures never publish pages',async t=>{
  const server=mediaServer({token,attachmentOrigin:'https://api.example',publicOrigin:'http://127.0.0.1:8086',fetcher:async()=>new Response('%PDF-bad',{headers:{'content-type':'application/pdf'}}),render:async()=>{throw new Error('malformed PDF');}});
  server.listen(0,'127.0.0.1');await once(server,'listening');t.after(()=>new Promise(resolve=>server.close(resolve)));
  const response=await fetch(`http://127.0.0.1:${server.address().port}/render`,{method:'POST',headers:{authorization:`Bearer ${token}`},body:JSON.stringify({url:'https://api.example/v1/attachments/att_abcd/content?token=read_abcd'})});
  assert.equal(response.status,400);assert.deepEqual(await response.json(),{error:'conversion_failed'});
});

test('session deletion revokes page URLs and prevents a late render from publishing again',async t=>{
  let enter,finish;const entered=new Promise(resolve=>enter=resolve),done=new Promise(resolve=>finish=resolve);
  const server=mediaServer({token,attachmentOrigin:'https://api.example',publicOrigin:'http://127.0.0.1:8086',fetcher:async()=>new Response('%PDF-fixture',{headers:{'content-type':'application/pdf'}}),render:async()=>{enter();await done;return [Buffer.from('private page')];}});
  server.listen(0,'127.0.0.1');await once(server,'listening');t.after(()=>new Promise(resolve=>server.close(resolve)));
  const base=`http://127.0.0.1:${server.address().port}`,post=(path,body)=>fetch(base+path,{method:'POST',headers:{authorization:`Bearer ${token}`},body:JSON.stringify(body)});
  const input={tenant:'a',session:'owned',url:'https://api.example/v1/attachments/att_abcd/content?token=read_abcd'};
  const pending=post('/render',input);await entered;assert.equal((await post('/delete',{tenant:'a',session:'owned'})).status,200);finish();assert.equal((await pending).status,400);assert.equal((await post('/render',input)).status,400);
});

test('saturated conversion rejects work while health and scoped deletion remain available, then recovers', {timeout:10000}, async t=>{
  const pending=new Map(),activeUIDs=new Set(),aborted=[];
  let admit,block=true,downloads=0,peak=0;
  const admitted=new Promise(resolve=>admit=resolve);
  const server=mediaServer({
    token,attachmentOrigin:'https://api.example',publicOrigin:'http://127.0.0.1:8086',
    fetcher:async url=>{
      downloads++;
      return new Response(url.pathname.split('/')[3],{headers:{'content-type':'application/pdf'}});
    },
    render:async(bytes,uid,signal)=>{
      const key=bytes.toString();
      assert.equal(activeUIDs.has(uid),false,'concurrent jobs cannot share a parser UID');
      activeUIDs.add(uid);peak=Math.max(peak,activeUIDs.size);
      let abort;
      try {
        if(!block)return [Buffer.from('recovered')];
        const result=new Promise((resolve,reject)=>{
          abort=()=>{aborted.push(key);reject(signal.reason);};
          pending.set(key,{resolve,reject});
          signal.addEventListener('abort',abort,{once:true});
          if(signal.aborted)abort();
        });
        if(activeUIDs.size===4)admit();
        return await result;
      } finally {
        if(abort)signal.removeEventListener('abort',abort);
        pending.delete(key);activeUIDs.delete(uid);
      }
    },
  });
  t.after(async()=>{
    for(const job of pending.values())job.reject(new Error('fixture cleanup'));
    server.closeAllConnections();
    await new Promise(resolve=>server.close(resolve));
  });
  server.listen(0,'127.0.0.1');await once(server,'listening');
  const base=`http://127.0.0.1:${server.address().port}`;
  const post=(path,body)=>fetch(base+path,{method:'POST',headers:{authorization:`Bearer ${token}`},body:JSON.stringify(body)});
  const input=i=>({tenant:'a',session:`s${i}`,url:`https://api.example/v1/attachments/att_${i.toString(16).padStart(4,'0')}/content?token=read_abcd`});
  const work=Array.from({length:4},(_,i)=>post('/render',input(i)));
  await admitted;
  const rejected=await Promise.all(Array.from({length:32},(_,i)=>post('/render',input(i+4))));
  for(const response of rejected)assert.equal(response.status,503);
  assert.equal(downloads,4);
  assert.equal((await fetch(base+'/health')).status,200);
  assert.equal((await post('/delete',{tenant:'a',session:'s0'})).status,200);
  assert.equal((await work[0]).status,400);
  assert.deepEqual(aborted,['att_0000']);
  assert.equal(activeUIDs.size,3);
  block=false;
  assert.equal((await post('/render',input(4))).status,200);
  for(const job of pending.values())job.resolve([Buffer.from('independent page')]);
  for(const response of await Promise.all(work.slice(1)))assert.equal(response.status,200);
  assert.equal(activeUIDs.size,0);
  assert.equal(peak,4);
});

test('repeated download and parser failures release conversion admission slots', {timeout:10000}, async t=>{
  let fault='download';
  const server=mediaServer({
    token,attachmentOrigin:'https://api.example',publicOrigin:'http://127.0.0.1:8086',
    fetcher:async()=>{
      if(fault==='download')throw new Error('injected download failure');
      return new Response('%PDF-fixture',{headers:{'content-type':'application/pdf'}});
    },
    render:async()=>{
      if(fault==='render')throw new Error('injected parser failure');
      return [Buffer.from('recovered page')];
    },
  });
  server.listen(0,'127.0.0.1');await once(server,'listening');
  t.after(()=>new Promise(resolve=>{server.closeAllConnections();server.close(resolve);}));
  const request=()=>fetch(`http://127.0.0.1:${server.address().port}/render`,{
    method:'POST',headers:{authorization:`Bearer ${token}`},
    body:JSON.stringify({tenant:'a',session:'s',url:'https://api.example/v1/attachments/att_abcd/content?token=read_abcd'}),
  });
  for(const stage of ['download','render','download','render','download','render']){
    fault=stage;assert.equal((await request()).status,400);
  }
  fault=null;
  const response=await request();
  assert.equal(response.status,200);
  assert.equal((await response.json()).length,1);
});

test('bounded downloads stop reading and close their source at the byte limit',async()=>{
  let closed=false,overread=false;
  async function* source(){
    try {yield Buffer.from('ab');yield Buffer.from('cde');overread=true;yield Buffer.from('unused');}
    finally {closed=true;}
  }
  await assert.rejects(bounded(source(),4),/byte limit/);
  assert.equal(closed,true);
  assert.equal(overread,false);
  assert.equal((await bounded([Buffer.from('ab'),Buffer.from('cd')],4)).toString(),'abcd');
});

test('body deadlines and disconnects reclaim exactly four distinct parser slots', {timeout:10000}, async t=>{
  const deadlines=[],bodyDeadlines=new Map(),clients=[],activeUIDs=new Set();
  const timeout=globalThis.setTimeout;
  t.mock.method(globalThis,'setTimeout',(callback,ms,...args)=>{
    if(ms===60000)deadlines.push(callback);
    return timeout(callback,ms,...args);
  });
  let release,block=false,downloads=0,received=0;
  const held=new Promise(resolve=>release=resolve);
  const server=mediaServer({
    token,attachmentOrigin:'https://api.example',publicOrigin:'http://127.0.0.1:8086',
    fetcher:async()=>{
      downloads++;
      return new Response('%PDF-fixture',{headers:{'content-type':'application/pdf'}});
    },
    render:async(_bytes,uid)=>{
      assert.equal(activeUIDs.has(uid),false,'a parser UID was released more than once');
      activeUIDs.add(uid);
      try {
        server.emit('fixture:rendering');
        if(activeUIDs.size===4)server.emit('fixture:full');
        if(block)await held;
        return [Buffer.from('page')];
      } finally {activeUIDs.delete(uid);}
    },
  });
  t.after(async()=>{
    release();
    for(const client of clients)client.destroy();
    server.closeAllConnections();
    await new Promise(resolve=>server.close(resolve));
  });
  const bodies=once(server,'fixture:bodies',{signal:AbortSignal.timeout(3000)});
  server.on('request',(req,res)=>{
    if(req.url!=='/render' || req.headers['content-length']!=='8192')return;
    bodyDeadlines.set(req.headers['x-fixture-body'],deadlines.at(-1));
    if(req.headers['x-fixture-body']==='1')res.once('close',()=>server.emit('fixture:disconnected'));
    if(++received===4)server.emit('fixture:bodies');
  });
  server.listen(0,'127.0.0.1');await once(server,'listening');
  const base=`http://127.0.0.1:${server.address().port}`;
  const convert=async()=>{
    const response=await fetch(base+'/render',{method:'POST',headers:{authorization:`Bearer ${token}`},
      body:JSON.stringify({tenant:'a',session:'healthy',url:'https://api.example/v1/attachments/att_abcd/content?token=read_abcd'})});
    await response.arrayBuffer();
    return response.status;
  };
  for(let i=0;i<4;i++){
    const client=request(base+'/render',{method:'POST',headers:{authorization:`Bearer ${token}`,'content-length':'8192','x-fixture-body':String(i)}});
    client.on('error',()=>{});
    client.on('response',response=>response.resume());
    clients.push(client);
    client.write('{');
  }
  await bodies;
  const expired=clients.map((_,index)=>bodyDeadlines.get(String(index)));
  assert.equal(bodyDeadlines.size,4);
  assert.equal(await convert(),503);
  assert.equal(downloads,0);
  assert.equal((await fetch(base+'/health')).status,200);
  expired[0]();
  await yieldIO();
  assert.equal(await convert(),200,'a timed-out incomplete body retained its slot');
  block=true;
  const first=once(server,'fixture:rendering',{signal:AbortSignal.timeout(3000)});
  const work=[convert()];
  await first;
  const disconnected=once(server,'fixture:disconnected',{signal:AbortSignal.timeout(3000)});
  clients[1].destroy();
  await disconnected;
  await yieldIO();
  const second=once(server,'fixture:rendering',{signal:AbortSignal.timeout(3000)});
  work.push(convert());
  await second;
  for(const fire of expired)fire();
  await yieldIO();
  const full=once(server,'fixture:full',{signal:AbortSignal.timeout(3000)});
  work.push(convert(),convert());
  await full;
  assert.equal(activeUIDs.size,4);
  assert.equal(await convert(),503,'duplicate cancellation increased capacity');
  release();
  assert.deepEqual(await Promise.all(work),[200,200,200,200]);
  assert.equal(activeUIDs.size,0);
});

test('cancelled downloads release their reader and slot without publishing or stopping peers', {timeout:10000}, async t=>{
  let enter,cancelled=0,renders=0;
  const entered=new Promise(resolve=>enter=resolve);
  const stalled=new ReadableStream({start(controller){controller.enqueue(Buffer.from('%PDF-'));},cancel(){cancelled++;}});
  const server=mediaServer({
    token,attachmentOrigin:'https://api.example',publicOrigin:'http://127.0.0.1:8086',
    fetcher:async url=>{
      if(url.pathname.includes('att_dead')){enter();return new Response(stalled,{headers:{'content-type':'application/pdf'}});}
      return new Response('%PDF-fixture',{headers:{'content-type':'application/pdf'}});
    },
    render:async()=>{renders++;return [Buffer.from('page')];},
  });
  server.listen(0,'127.0.0.1');await once(server,'listening');
  t.after(()=>new Promise(resolve=>{server.closeAllConnections();server.close(resolve);}));
  const base=`http://127.0.0.1:${server.address().port}`;
  const post=(path,input)=>fetch(base+path,{method:'POST',headers:{authorization:`Bearer ${token}`},body:JSON.stringify(input)});
  const pending=post('/render',{tenant:'a',session:'cancelled',url:'https://api.example/v1/attachments/att_dead/content?token=read_abcd'});
  await entered;
  assert.equal((await post('/delete',{tenant:'a',session:'cancelled'})).status,200);
  assert.equal((await pending).status,400);
  assert.equal(cancelled,1);
  assert.equal(stalled.locked,false);
  assert.equal(renders,0);
  const recovered=await post('/render',{tenant:'a',session:'peer',url:'https://api.example/v1/attachments/att_abcd/content?token=read_abcd'});
  assert.equal(recovered.status,200);
  assert.equal((await recovered.json()).length,1);
  assert.equal(renders,1);
});

test('bounded web readers cancel and unlock even when source cleanup remains pending', {timeout:2000}, async()=>{
  for(const alreadyAborted of [false,true]){
    const controller=new AbortController(),reason=new Error('read cancelled');
    let cancelled=0,release;
    const cleanup=new Promise(resolve=>release=resolve);
    const source=new ReadableStream({cancel(){cancelled++;return cleanup;}});
    try {
      if(alreadyAborted)controller.abort(reason);
      const reading=bounded(source,4,controller.signal);
      controller.abort(reason);
      await assert.rejects(reading,error=>error===reason);
      assert.equal(cancelled,1);
      assert.equal(source.locked,false);
    } finally {release();}
  }
  let cancelled=0;
  const source=new ReadableStream({start(controller){controller.enqueue(Buffer.from('large'));},cancel(){cancelled++;}});
  await assert.rejects(bounded(source,4),/byte limit/);
  assert.equal(cancelled,1);
  assert.equal(source.locked,false);
});

test('rejecting download headers still cancels the owned upstream response', {timeout:5000}, async t=>{
  const upstream=createServer((_req,res)=>{
    res.writeHead(200,{'content-type':'text/plain'});
    res.write('not a PDF');
    res.once('close',()=>upstream.emit('fixture:cancelled'));
  });
  upstream.listen(0,'127.0.0.1');await once(upstream,'listening');
  t.after(()=>new Promise(resolve=>{upstream.closeAllConnections();upstream.close(resolve);}));
  const origin=`http://127.0.0.1:${upstream.address().port}`;
  const server=mediaServer({token,attachmentOrigin:origin,publicOrigin:'http://127.0.0.1:8086',
    render:async()=>{assert.fail('an invalid download reached the parser');}});
  server.listen(0,'127.0.0.1');await once(server,'listening');
  t.after(()=>new Promise(resolve=>{server.closeAllConnections();server.close(resolve);}));
  const cancelled=once(upstream,'fixture:cancelled',{signal:AbortSignal.timeout(3000)});
  const response=await fetch(`http://127.0.0.1:${server.address().port}/render`,{
    method:'POST',headers:{authorization:`Bearer ${token}`},
    body:JSON.stringify({tenant:'a',session:'s',url:`${origin}/v1/attachments/att_abcd/content?token=read_abcd`}),
  });
  assert.equal(response.status,400);
  await response.arrayBuffer();
  await cancelled;
});
