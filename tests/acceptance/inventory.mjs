import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
const base=process.env.APPLICATION_URL;
assert.ok(base, 'application URL required');
const output='/evidence';
async function ready(){for(let n=0;n<100;n++){try{if((await fetch(base+'/api/products')).ok)return}catch{}await new Promise(r=>setTimeout(r,100));}throw Error('application failed to start');}
async function post(path,body,status=200){const r=await fetch(base+path,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});assert.equal(r.status,status);return r.json();}
let browser;
try {
 await ready();
 browser=await chromium.launch({headless:true,chromiumSandbox:true});
 const page=await browser.newPage();await page.goto(base);
 if(process.env.PHASE !== 'after') {
 await page.getByLabel('Name').fill('Widget');await page.getByLabel('Stock').fill('5');await page.getByRole('button',{name:'Add product',exact:true}).click();
 await page.getByText('Widget:').waitFor();await page.getByRole('button',{name:'Reserve one',exact:true}).click();
 await page.waitForFunction(()=>document.querySelector('output')?.textContent==='4');
 const [p]=await (await fetch(base+'/api/products')).json();
 const reservation={product:p.id,quantity:2,key:'stable-key'};
 assert.equal((await post('/api/reservations',reservation)).replayed,false);
 assert.equal((await post('/api/reservations',reservation)).replayed,true);
 await post('/api/reservations',{...reservation,quantity:1},409);
 await post('/api/reservations',{...reservation,key:'insufficient',quantity:99},409);
 await post('/api/reservations',{...reservation,key:'invalid',quantity:0},422);
 assert.equal((await (await fetch(base+'/api/products')).json())[0].stock,2);
 }
 assert.equal((await (await fetch(base+'/api/products')).json())[0].stock,2);
 await page.reload();await page.waitForFunction(()=>document.querySelector('output')?.textContent==='2');
 await page.screenshot({path:`${output}/inventory.png`,fullPage:true});
 await fs.writeFile(`${output}/result.json`,JSON.stringify({passed:true,phase:process.env.PHASE,checks:['UI create/reserve','private quantity contract','idempotency','conflicting idempotency key','insufficient stock','restart persistence'],chromiumSandbox:true,human_review:'pending'}));
} finally {await browser?.close();}
