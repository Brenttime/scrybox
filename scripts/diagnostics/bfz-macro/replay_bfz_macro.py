"""Deterministic negative-control replay, independent of OCR and scanner state.
Usage: python replay_bfz_macro.py AUDIT_DIR INDEX_JSON CONTROL_JPEG_DIR OUT_JSON
Run alongside bfzmacro.py. AUDIT_DIR holds 250[ a ]..274[ a ].jpg + refs.json.
"""
import json,sys
from pathlib import Path
from collections import Counter,defaultdict
from bfzmacro import cv2,np,inspect

D,idx,ctrl,out=map(Path,sys.argv[1:]); rng=np.random.default_rng(127039)
rows=[]; cv2.setNumThreads(1)
def sample(group,key,kind,expected,img):
    got,ev=inspect(img); rows.append(dict(group=group,key=key,kind=kind,expected=expected,got=got,evidence=ev))
def resize(a,w): return cv2.resize(a,(w,round(w*1.4)),interpolation=cv2.INTER_AREA)
def corners(w,h):return np.float32([[0,0],[w-1,0],[w-1,h-1],[0,h-1]])
def warp(a,p,q,wh):return cv2.warpPerspective(a,cv2.getPerspectiveTransform(np.float32(p),np.float32(q)),wh,borderValue=(81,79,74))
def phone(a,w,jitters):
    h=round(w*1.4); small=resize(a,w);p=corners(w,h); q=p.copy();q-=p.mean(0);q[:,0]*=.94;q+=np.float32([240,320]);q+=rng.uniform(-w*.035,w*.035,(4,2)).astype('float32'); f=warp(small,p,q,(480,640));f=np.uint8(np.clip(cv2.GaussianBlur(f,(3,3),.6)*.86+12+rng.normal(0,2,f.shape),0,255));ok,buf=cv2.imencode('.jpg',f,[cv2.IMWRITE_JPEG_QUALITY,78]);assert ok;f=cv2.imdecode(buf,1)
    for jitter in jitters:
        b=q+rng.uniform(-jitter,jitter,(4,2)).astype('float32');yield warp(f,b,corners(210,294),(210,294))

def main():
    refs=json.loads((D/'refs.json').read_text()); assert {t[0] for t in refs}=={str(i)+s for i in range(250,275) for s in ('','a')}; assert len(refs)==50
    for k,name,*_ in refs:
        n=int(k.rstrip('a')); group='dev' if n in (250,255) else 'new-art' if n<260 else 'new-color';expected='regular' if k.endswith('a') else 'full'; opp='full' if expected=='regular' else 'regular'
        a=cv2.imread(str(D/(k+'.jpg'))); b=cv2.imread(str(D/(str(n)+('' if k.endswith('a') else 'a')+'.jpg')));sample(group,k,'reference',expected,a)
        for w in (188,243,406):
            for j,img in zip((0,2,5,10),phone(a,w,(0,2,5,10))):sample(group,k,f'phone-w{w}-j{j}',expected,img)
        a=resize(a,210);b=resize(b,210)
        def neg(kind,img):sample(group,k,kind,None,img)
        for axis in (0,1):
            for t in (.32,.5,.68):
                c=a.copy();i=round(c.shape[axis]*t);c.swapaxes(0,axis)[i:]=b.swapaxes(0,axis)[i:];neg(f'mix-axis{axis}-{t}',c)
        for tag,ys,xs in [('crown',slice(218,266),slice(78,132)),('rail',slice(30,122),slice(7,28)),('panel',slice(190,268),slice(58,157)),('art',slice(75,156),slice(53,158)),('footer',slice(271,None),slice(None))]:
            c=a.copy();c[ys,xs]=(84,127,177);neg('occlude-'+tag,c)
        for tag,c in [('left',a[:,32:]),('right',a[:,:-32]),('top',a[42:]),('bottom',a[:-42])]:neg('reboxed-crop-'+tag,c)
        # Lateral no-gap overlay. Incoming face is complete; probe both its true
        # box and stale outgoing box, which contains two faces. Both directions.
        for sign in (-1,1):
            for offset in (21,70,105,147,189):
                canvas=np.full((294,630,3),93,'uint8');canvas[:,210:420]=a;i=210+sign*offset;canvas[:,i:i+210]=b
                neg(f'swap-stale-{offset}',canvas[:,210:420]);sample(group,k,f'swap-incoming-{offset}',opp,canvas[:,i:i+210])
        # Exposed diagonal portion of a card atop the lower/right corner of a pile.
        for off in (25,100,157):
            c=a.copy();c[off:,off:]=b[:294-off,:210-off];neg(f'pile-{off}',c)
    index=json.loads(idx.read_text()); cs={p.stem:p for p in ctrl.glob('*.jpg')}
    for key,r in index.items():
        if r['id'] not in cs or r['set']=='bfz':continue
        a=cv2.imread(str(cs[r['id']]));kind='nonland' if 'Land' not in r['type'] else 'other-land';sample('controls',key,kind,None,a);sample('controls',key,kind+'-phone',None,next(phone(a,243,(2,))))
    out.write_text(json.dumps(rows,indent=1)); counts=defaultdict(Counter)
    for r in rows:
        if r['group']=='dev':continue
        g=r['group'];k=r['kind'];got=r['got'];ex=r['expected'];column='abstain' if got is None else 'correct' if got==ex else 'wrong';counts[(g,k)][column]+=1
    for (g,k),c in sorted(counts.items()):print(g,k,*[c[t] for t in ('correct','abstain','wrong')]);print('',end='')
if __name__=='__main__':main()
