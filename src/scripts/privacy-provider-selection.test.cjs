const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs/promises')
const { transform } = require('esbuild')
async function run(candidates, inference, request, lastProvider = null) {
  const withoutImports = source => source.replace(/^import[^\r\n]*(?:\r?\n|$)/gm, '').replace(/^export /gm, '')
  const files = await Promise.all([
    fs.readFile(`${__dirname}/../src/utils/inferenceSession.ts`, 'utf8'),
    fs.readFile(`${__dirname}/../src/utils/privacyProviderSelection.ts`, 'utf8'),
  ])
  const {code} = await transform(files.map(withoutImports).join('\n'), {loader:'ts',format:'cjs',define:{'import.meta.env':'{}'}})
  const saved=[],events=[]
  const select = new Function('invoke','isLocalModelTag','fetch','localStorage','window',code+'\nreturn selectPrivacyProvider;')(
    async name=>{assert.equal(name,'privacy_provider_candidates');return candidates},
    name=>!name.includes('cloud'),
    async (url, opts={})=>request(new URL(url).pathname,opts.body?JSON.parse(opts.body):null),
    {getItem:key=>key===`knap.last-provider.${inference}`?lastProvider:null,setItem:(...args)=>saved.push(args)}, {dispatchEvent:event=>events.push(event.type)},
  )
  return { selected:await select(inference),saved,events }
}
const ok = data=>({ok:true,status:200,json:async()=>({success:true,...data})})
test('privacy switch selects the first configured eligible route and notifies labels', async()=>{
  const calls=[]
  const result=await run([{provider:'knapsack',model:'auto'}],'zero-retention',async(path,body)=>{calls.push({path,body});return ok({})})
  assert.equal(result.selected,'knapsack')
  assert.deepEqual(calls,[{path:'/api/clawd/service/set-api-key',body:{provider:'knapsack',model:'auto',key:'',inference_only:true}}])
  assert.deepEqual(result.events,['provider-settings-changed'])
})
test('an unavailable eligible provider does not hide another configured route',async()=>{
  const result=await run([{provider:'knapsack',model:'auto'},{provider:'trustedrouter',model:'trustedrouter/zdr'}],'zero-retention',async(path,body)=>body.provider==='knapsack'?{ok:false,status:400,json:async()=>({message:'expired'})}:ok({}))
  assert.equal(result.selected,'trustedrouter')
  assert.equal(result.saved.length,1)
})
test('on-device mode discovers installed local models and never chooses a cloud tag',async()=>{
  const calls=[]
  const result=await run([],'local-only',async(path,body)=>{
    calls.push({path,body})
    return path.endsWith('/models')?ok({models:[{name:'remote:cloud'},{name:'qwen3:4b'}]}):ok({})
  })
  assert.equal(result.selected,'ollama')
  assert.deepEqual(calls,[
    {path:'/api/knapsack/ollama/models',body:null},
    {path:'/api/knapsack/ollama/configure',body:{enabled:true,cloud:false,model:'qwen3:4b',base_url:'http://127.0.0.1:11434',activate:true}},
  ])
})
test('no eligible routes leaves the chosen privacy policy intact',async()=>{
  const result=await run([],'zero-retention',()=>assert.fail('No fallback network call'))
  assert.equal(result.selected,null)
  assert.deepEqual(result.saved,[])
})

test('a returning mode prefers its last still-eligible provider, never an excluded one', async () => {
  const candidates = [{provider:'knapsack',model:'auto'},{provider:'trustedrouter',model:'trustedrouter/zdr'}]
  assert.equal((await run([...candidates],'zero-retention',()=>ok({}),'trustedrouter')).selected,'trustedrouter')
  assert.equal((await run([...candidates],'zero-retention',()=>ok({}),'openai')).selected,'knapsack')
})

test('an uncertain provider restart never switches to a second route', async () => {
  let calls = 0
  const candidates = [{provider:'knapsack',model:'auto'},{provider:'trustedrouter',model:'trustedrouter/zdr'}]
  await assert.rejects(run(candidates,'zero-retention',async()=>{
    calls++
    return {ok:false,status:503,json:async()=>({success:false})}
  }), /provider did not confirm/)
  assert.equal(calls,1)
})
