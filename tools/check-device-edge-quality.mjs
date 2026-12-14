import { spawnSync } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';
const repo=resolve(import.meta.dirname,'..');
const directory=resolve(repo,'ui/assets/device-animations');
const manifest=JSON.parse(await readFile(resolve(directory,'provenance.json'),'utf8'));
for(const asset of manifest.assets){
 assert.equal(asset.width,asset.sourceWidth,`${asset.key}: preserve native width`);
 assert.equal(asset.height,asset.sourceHeight,`${asset.key}: preserve native height`);
 assert.ok(asset.filter.includes('alphaextract')&&asset.filter.includes('gblur='),`${asset.key}: antialias alpha only`);
}
const alpha=file=>{
 const result=spawnSync('ffmpeg',['-hide_banner','-loglevel','error','-c:v','libvpx-vp9','-i',file,'-ss','1','-vf','alphaextract,scale=528:264:flags=lanczos','-frames:v','1','-pix_fmt','gray','-f','rawvideo','pipe:1'],{maxBuffer:4*1024*1024,windowsHide:true});
 assert.equal(result.status,0,result.stderr.toString());
 assert.equal(result.stdout.length,528*264);
 return result.stdout;
};
const transitions=data=>{
 let sharp=0;
 for(let y=1;y<264;y++)for(let x=1;x<528;x++){
  const i=y*528+x;
  if(Math.abs(data[i]-data[i-1])>192)sharp++;
  if(Math.abs(data[i]-data[i-528])>192)sharp++;
 }
 return sharp;
};
const before=transitions(alpha(resolve(repo,'.build/edge-quality/v4-assets/airpods-pro-2.webm')));
const after=transitions(alpha(resolve(directory,'airpods-pro-2.webm')));
assert.ok(after<before,'Refined Pro2 alpha must have fewer abrupt edge transitions at2xpopup display scale');
console.log(JSON.stringify({nativeDimensionsVerified:manifest.assets.length,pro2SharpTransitionsBefore:before,pro2SharpTransitionsAfter:after,reductionPercent:Math.round((1-after/before)*100)}));
