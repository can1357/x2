#!/usr/bin/env python3
"""Generate legacy codec maps with CPython 3.14.6; no Unicode inversion assumptions.

Run: /Users/can/.local/share/uv/python/cpython-3.14.6-macos-aarch64-none/bin/python3.14 crates/builtins/generate_cjk.py
"""
import codecs
import hashlib
import json
from pathlib import Path
import struct
import sys
from concurrent.futures import ProcessPoolExecutor

SETS = {
    'jp': 'shift_jis cp932 euc_jp shift_jis_2004 euc_jis_2004 euc_jisx0213 shift_jisx0213',
    'kr': 'euc_kr cp949 johab',
    'cn': 'gb2312 gbk gb18030 hz',
    'tw': 'big5 cp950',
    'hk': 'big5hkscs',
    'iso2022': 'iso2022_jp iso2022_jp_1 iso2022_jp_2 iso2022_jp_2004 iso2022_jp_3 iso2022_jp_ext iso2022_kr',
}
OUT = Path(__file__).parent / 'src/stdlib/cjk/tables'

def generate(name):
    encoder=codecs.getencoder(name)
    decoder=codecs.getdecoder(name)
    enc={}; dec={}; pairs={}
    for cp in range(0x110000):
        if 0xd800 <= cp <= 0xdfff: continue
        try:b=encoder(chr(cp),'strict')[0]
        except UnicodeError:continue
        enc[cp]=b
    candidates={bytes([x]) for x in range(256)}
    candidates.update(bytes([a,b]) for a in range(128,256) for b in range(256))
    candidates.update(enc.values())
    if name.startswith('euc_j'):
        candidates.update(bytes([0x8f,a,b]) for a in range(0xa1,0xff) for b in range(0xa1,0xff))
    for b in candidates:
        try:s=decoder(b,'strict')[0]
        except UnicodeError:continue
        if not s or len(s)>2:continue
        if len(s)==2:pairs[b]=tuple(map(ord,s))
        else:dec[b]=ord(s)
    # Four-byte GB18030 mappings are linear in mixed-radix pointer space.
    if name=='gb18030':
        for i in range(126*10*126*10):
            # The first digit uses 12600 positions, not 1260.
            b=bytes([129+i//12600,48+(i//1260)%10,129+(i//10)%126,48+i%10])
            try:s=decoder(b,'strict')[0]
            except UnicodeError:continue
            if len(s)==1:dec[b]=ord(s)
    payload=bytearray(b'CKM1')
    for mapping in (enc,dec):
        rows=[]
        entries=sorted(mapping.items(),key=lambda kv: (len(kv[0]),kv[0]) if mapping is dec else kv[0])
        for k,v in entries:
            key=k if mapping is enc else int.from_bytes(k,'big')
            value=int.from_bytes(v,'big') if mapping is enc else v
            width=len(v) if mapping is enc else len(k)
            if rows and rows[-1][1]+1==key and rows[-1][2]+key-rows[-1][0]==value and rows[-1][3]==width:
                rows[-1]=(rows[-1][0],key,rows[-1][2],width)
            else:rows.append((key,key,value,width))
        payload+=struct.pack('<I',len(rows))
        for a,b,v,w in rows:
            payload+=a.to_bytes(16,'little')+b.to_bytes(16,'little')+bytes([w])+v.to_bytes(16,'little')
    payload+=struct.pack('<I',len(pairs))
    for b,(a,c) in sorted(pairs.items()):payload+=struct.pack('<B',len(b))+b+struct.pack('<II',a,c)
    sha=hashlib.sha256(payload).hexdigest()
    OUT.mkdir(parents=True,exist_ok=True)
    (OUT/(name+'.bin')).write_bytes(payload)
    return name,{'sha256':sha,'bytes':len(payload),'encoded':len(enc),'decoded':len(dec),'pairs':len(pairs)}

if __name__=='__main__':
    if sys.version_info[:3] != (3,14,6):raise SystemExit('requires CPython 3.14.6')
    with ProcessPoolExecutor(max_workers=8) as pool: result=dict(pool.map(generate,[n for s in SETS.values() for n in s.split()]))
    (OUT/'manifest.json').write_text(json.dumps(result,sort_keys=True,indent=2)+'\n')
