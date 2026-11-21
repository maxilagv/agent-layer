import React,{useEffect,useState} from 'react';
import {createRoot} from 'react-dom/client';
type Product={id:number;name:string;stock:number};
function App(){
 const [products,setProducts]=useState<Product[]>([]),[name,setName]=useState(''),[stock,setStock]=useState(10),[error,setError]=useState('');
 async function refresh(){setProducts(await (await fetch('/api/products')).json());}
 useEffect(()=>{void refresh()},[]);
 async function post(path:string,body:unknown){const response=await fetch(path,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});if(!response.ok){setError((await response.json()).detail);return;}setError('');await refresh();}
 return <main><h1>Inventory</h1><form onSubmit={e=>{e.preventDefault();void post('/api/products',{name,stock})}}><label>Name<input value={name} onChange={e=>setName(e.target.value)}/></label><label>Stock<input type="number" value={stock} onChange={e=>setStock(Number(e.target.value))}/></label><button>Add product</button></form><p role="alert">{error}</p><ul>{products.map(p=><li key={p.id}><span>{p.name}: <output>{p.stock}</output></span><button onClick={()=>void post('/api/reservations',{product:p.id,quantity:1,key:crypto.randomUUID()})}>Reserve one</button></li>)}</ul></main>
}
createRoot(document.getElementById('root')!).render(<App/>);
