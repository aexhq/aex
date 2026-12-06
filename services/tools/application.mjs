import { createHash, randomBytes } from 'node:crypto';
import { publicJSON } from './outbound.mjs';
import { failure } from './common.mjs';
import { isDeepStrictEqual } from 'node:util';

export class Applications {
  constructor({journal,callbackOrigin,outbound=publicJSON,now=Date.now}){
    const origin=new URL(callbackOrigin);if(origin.origin!==callbackOrigin || origin.protocol!=='https:')throw new Error('application completion requires an HTTPS public origin');
    Object.assign(this,{journal,callbackOrigin,outbound,now});this.waiters=new Map();this.active=new Set();
  }
  async invoke(operation,context,request,admitted,signal,progress=()=>{}) {
    const grant=context.parameters.authorization,controller=new AbortController(),active={grant,controller};
    const abort=()=>controller.abort(signal.reason);signal.addEventListener('abort',abort,{once:true});if(signal.aborted)abort();
    const deadline=Math.min(admitted.expires_ms,this.now()+admitted.parameters.timeout_ms),timer=setTimeout(()=>controller.abort(),Math.max(0,deadline-this.now()));
    this.active.add(active);
    try {return await this.dispatch(operation,context,request,admitted,controller.signal,progress,deadline);}
    finally {clearTimeout(timer);signal.removeEventListener('abort',abort);controller.abort();this.active.delete(active);}
  }
  async dispatch(operation,context,request,admitted,signal,progress,deadline) {
    const key=`application:${context.session}:${request.call_id}`;
    const grant=context.parameters.authorization;
    if(await this.journal.get(`revoked:${grant}`))return failure('application binding was revoked; no action dispatched');
    const previous=await this.journal.get(key);
    if(previous)return previous.result??failure('application invocation was already dispatched; outcome is unknown',true);
    const credential=context.credential?.token;
    if(typeof credential!=='string' || credential.length<32 || credential.length>4096)return failure('application credential unavailable');
    const tool=admitted.parameters.tools.find(tool=>tool.name===operation);
    if(!tool)return failure('application operation is unavailable');
    const token=randomBytes(32).toString('hex'),verifier=createHash('sha256').update(token).digest('hex');
    if(!await this.journal.compareExchange(key,null,{id:key,grant,tenant:context.tenant,session:context.session,verifier,deadline,phase:'dispatched'})) {
      const saved=await this.journal.get(key);
      return saved?.result??failure('application invocation was already dispatched; outcome is unknown',true);
    }
    const committed=new Promise(resolve=>{this.waiters.set(verifier,{key,grant,resolve,progress});});
    try {
      signal.throwIfAborted();
      const pending=this.outbound(admitted.parameters.endpoint,{token:credential,signal,body:{...request,tool,deadline_at_ms:deadline,completion:{url:`${this.callbackOrigin}/v1/tool-completions/${token}`}}}).then(response=>{
        if(response?.content && Array.isArray(response.content))return response;
        throw new Error('invalid application result');
      }).catch(()=>failure('application request ended without a committed result; remote outcome may be unknown',true));
      const response=await Promise.race([pending,committed]);
      const saved=await this.journal.get(key);
      if(!saved || saved.verifier!==verifier || saved.grant!==grant)return failure('application invocation was revoked; remote outcome may be unknown',true);
      return await this.commit(saved,response,'returned');
    } finally {this.waiters.delete(verifier);}
  }
  async commit(job,response,phase) {
    const next=job.result?job:{...job,result:response,phase};
    if(await this.journal.compareExchange(job.id,job,next))return next.result;
    const current=await this.journal.get(job.id);
    if(!current || current.verifier!==job.verifier || current.grant!==job.grant || !current.result)throw new Error('application invocation is no longer available');
    return current.result;
  }
  async complete(token,input) {
    const verifier=createHash('sha256').update(token).digest('hex');
    const job=await this.journal.completion(verifier);
    if(!job || job.deadline<=this.now())throw new Error('completion is expired or unknown');
    if(input?.type==='progress') {const pending=this.waiters.get(verifier);if(!pending)throw new Error('invocation is no longer attached');pending.progress(input.value);return {delivered:true};}
    const result=input?.type==='finish'?input.result:undefined;
    if(!result?.content || !Array.isArray(result.content))throw new Error('invalid tool result');
    const encoded=JSON.stringify(result);
    if(Buffer.byteLength(encoded)>2*1024*1024)throw new Error('invalid tool result');
    const response=JSON.parse(encoded);
    if(job.result && !isDeepStrictEqual(job.result,response))throw new Error('completion already committed');
    const committed=await this.commit(job,response,'finished');
    if(!isDeepStrictEqual(committed,response))throw new Error('completion already committed');
    this.waiters.get(verifier)?.resolve(committed);return {committed:true};
  }
  async maintain(control) {
    const pending=await control('pending'),errors=[];
    for(const grant of pending.grants)if(grant.provider==='application') {
      try {
        await this.journal.set(`revoked:${grant.authorization}`,{id:`revoked:${grant.authorization}`,phase:'revoked'});
        for(const pending of this.active)if(pending.grant===grant.authorization)pending.controller.abort();
        await this.journal.deleteGrant(grant.authorization);
        await control('cleaned',{authorization:grant.authorization,tenant:grant.tenant,session:grant.session});
      } catch(error){errors.push(error);}
    }
    if(errors.length)throw new AggregateError(errors,'application cleanup failed');
  }
}
