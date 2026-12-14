import { readFile, mkdir } from 'node:fs/promises';
import { resolve, extname } from 'node:path';
import assert from 'node:assert/strict';
const { chromium } = await import(new URL('../.build/popup-tests/node_modules/playwright/index.mjs', import.meta.url).href);
const repo = resolve(import.meta.dirname, '..');
const web = resolve(repo, 'src/WPods/web');
const labels = JSON.parse(await readFile(resolve(repo, 'src/WPods/locales/en-US.json'), 'utf8')).labels;
const browser = await chromium.launch({ channel: 'msedge', headless: true });
try {
 const page = await browser.newPage({ viewport: { width: 460, height: 820 } });
 const errors = [];
 page.on('pageerror', e => errors.push(e.message));
 await page.route('http://main.test/**', async route => {
  const name = new URL(route.request().url()).pathname.slice(1);
  try { await route.fulfill({body: await readFile(resolve(web,name)),contentType: ({'.js':'text/javascript','.css':'text/css','.html':'text/html','.webm':'video/webm','.png':'image/png'})[extname(name)] || 'application/octet-stream'}); }
  catch { await route.fulfill({status:404,body:'Missing'}); }
 });
 await page.addInitScript(() => {
  const listeners=[];
  window.chrome={webview:{postMessage:m=>{if(m.type==='ready')window.ready=true;},addEventListener:(_,fn)=>listeners.push(fn)}};
  window.send=m=>listeners.forEach(fn=>fn({data:m}));
 });
 await page.goto('http://main.test/index.html');
 await page.waitForFunction(()=>window.ready);
 let device={id:'test',name:'AirPods Pro 2',model:'AirPods Pro 2',art:'pro',animation:'airpods-pro-2',caps:[],conn:'notConnected',hasKeys:true,batteries:null,host:{micMode:'standard'},stemModes:[],saved:{}};
 const send=async m=>{await page.evaluate(m=>window.send(m),m);await page.evaluate(()=>new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(r))));};
 await send({type:'init',labels,lang:'en-US',rtl:false,theme:'light',useAccent:false,accent:null,visible:true,languages:[],language:'en-US',windowsLanguageName:'English',startup:false,showCasePopup:true,firstRun:false,adapterUnsupported:false,restartPending:false,update:{version:'test',available:null,status:'idle'},devices:[device],attached:null,selected:'test',state:null,mic:'notActive',micCatalog:{standard:[],voiceIsolation:[],wideSpectrum:[],enhancement:[]},micConfig:{modes:['standard'],models:{},enhancement:null},mixer:{devices:[]},hotkeys:{sounds:false,items:[]}});
 assert.equal(await page.locator('.wp-hero video').count(),1,'Main hero must use the device animation');
 await page.waitForFunction(()=>{const v=document.querySelector('.wp-hero video');return v&&!v.paused&&!v.hidden&&v.videoWidth===896;});
 await page.evaluate(()=>window.originalVideo=document.querySelector('.wp-hero video'));
 await send({type:'devices',devices:[{...device,conn:'connected'}],attached:'test'});
 assert.ok(await page.evaluate(()=>window.originalVideo===document.querySelector('.wp-hero video')),'Connection update must retain player');
 await send({type:'visibility',visible:false});
 assert.ok(await page.locator('.wp-hero video').evaluate(v=>v.paused),'Hidden app pauses video');
 await send({type:'visibility',visible:true});
 await page.waitForFunction(()=>!document.querySelector('.wp-hero video').paused);
 await page.locator('button').filter({hasText:labels['windows.title']}).first().click();
 assert.ok(await page.evaluate(()=>window.originalVideo.paused),'Navigation away pauses retained home player');
 await page.keyboard.press('Escape');
 await page.waitForFunction(()=>document.querySelector('.wp-hero video')&&!document.querySelector('.wp-hero video').paused);
 await page.emulateMedia({reducedMotion:'reduce'});
 await page.waitForFunction(()=>document.querySelector('.wp-hero video').paused);
 assert.ok(await page.locator('.wp-hero .wp-render-poster').isVisible(),'Reduced motion shows poster');
 await page.emulateMedia({reducedMotion:'no-preference'});
 device={...device,name:'AirPods Pro 3',model:'AirPods Pro 3',animation:'airpods-pro-3'};
 await send({type:'devices',devices:[device],attached:null});
 assert.ok(await page.evaluate(()=>window.originalVideo.paused&&!window.originalVideo.hasAttribute('src')),'Replacing model releases old player');
 assert.ok((await page.locator('.wp-hero video').getAttribute('src')).endsWith('airpods-pro-3.webm'));
 await page.waitForFunction(()=>!document.querySelector('.wp-hero video').hidden);
 await mkdir(resolve(repo,'dist/wpods-full-test-v6'),{recursive:true});
 await page.screenshot({path:resolve(repo,'dist/wpods-full-test-v6/app-principale.png')});
 await send({type:'devices',devices:[],attached:null});
 assert.equal(await page.locator('.wp-hero video').count(),0);
 assert.deepEqual(errors,[]);
 console.log('PASS: main hero animation, native resolution, connection continuity, visibility, navigation, reduced motion and model disposal');
} finally {await browser.close();}
