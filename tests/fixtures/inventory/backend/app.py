import os,sqlite3
from fastapi import FastAPI,HTTPException
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel,StrictInt
from company_stock import quantity
DB=os.environ.get('INVENTORY_DB','/tmp/inventory.sqlite')
app=FastAPI()
def connect():
    db=sqlite3.connect(DB,timeout=5)
    db.execute('CREATE TABLE IF NOT EXISTS products(id INTEGER PRIMARY KEY,name TEXT NOT NULL,stock INTEGER NOT NULL CHECK(stock>=0))')
    db.execute('CREATE TABLE IF NOT EXISTS reservations(key TEXT PRIMARY KEY,product INTEGER NOT NULL,quantity INTEGER NOT NULL)')
    return db
class Product(BaseModel):
    name:str
    stock:StrictInt
class Reservation(BaseModel):
    product:StrictInt
    quantity:StrictInt
    key:str
@app.post('/api/products')
def create(p:Product):
    if not p.name.strip() or p.stock<0:raise HTTPException(422,'invalid product')
    with connect() as db:
        result=db.execute('INSERT INTO products(name,stock) VALUES(?,?)',(p.name,p.stock))
        return {'id':result.lastrowid,'name':p.name,'stock':p.stock}
@app.get('/api/products')
def products():
    with connect() as db:return [dict(zip(('id','name','stock'),r)) for r in db.execute('SELECT id,name,stock FROM products ORDER BY id')]
@app.post('/api/reservations')
def reserve(r:Reservation):
    try:quantity(r.quantity)
    except ValueError as e:raise HTTPException(422,str(e))
    if not r.key or len(r.key)>128:raise HTTPException(422,'invalid key')
    with connect() as db:
        db.execute('BEGIN IMMEDIATE')
        prior=db.execute('SELECT product,quantity FROM reservations WHERE key=?',(r.key,)).fetchone()
        if prior:
            if prior!=(r.product,r.quantity):raise HTTPException(409,'key reused with different input')
            return {'key':r.key,'replayed':True}
        changed=db.execute('UPDATE products SET stock=stock-? WHERE id=? AND stock>=?',(r.quantity,r.product,r.quantity))
        if changed.rowcount!=1:raise HTTPException(409,'insufficient stock')
        db.execute('INSERT INTO reservations(key,product,quantity) VALUES(?,?,?)',(r.key,r.product,r.quantity))
        return {'key':r.key,'replayed':False}
app.mount('/',StaticFiles(directory=os.environ.get('INVENTORY_FRONTEND','frontend/dist'),html=True),name='ui')
