"""Offline BFZ macro-layout experiment; requires numpy and opencv-python-headless.
Input is one rectified RGB/BGR photo crop. Never establishes the set, number,
language, outline, or sameness of the card supplying the OCR. Not a resolver.
Geometry coordinates are pixels in a 210x294 rectification, NOT art descriptors.
"""
import cv2
import numpy as np


def inspect(image):
    a = cv2.resize(image, (210, 294), interpolation=cv2.INTER_AREA).astype('float32')
    # Maximum channel step retains equal-luminance colored frame boundaries.
    dx = np.max(np.abs(a[:, 2:] - a[:, :-2]), axis=2)
    dy = np.max(np.abs(a[2:] - a[:-2]), axis=2)
    dx = np.pad(dx, ((0,0),(1,1))); dy = np.pad(dy, ((1,1),(0,0)))
    def line(x1,x2,lo,hi):
        scores = np.mean(dy[lo:hi+1,x1:x2] >= 18, axis=1)
        i = int(scores.argmax()); return (lo+i, round(float(scores[i]), 2))
    def paired(y,r):
        left = line(29,72,y-r,y+r); right = line(140,182,y-r,y+r)
        return left[1]>=.78 and right[1]>=.78 and abs(left[0]-right[0])<=3
    def rail(rev,curve):
        g = dx[:,::-1] if rev else dx
        y = np.arange(35,116); base = (14+9*np.exp(-(y-35)/26)) if curve else np.full_like(y,14)
        # One offset for the entire rail, not independently picked edge fragments.
        x = np.rint(base).astype(int)
        return max(min(np.mean(g[y,x+off][s:e] >= 18) for s,e in [(0,13),(13,36),(36,81)]) for off in range(-3,4))
    curves=[rail(r,True) for r in (False,True)]; straight=[rail(r,False) for r in (False,True)]
    def medallion():
        # Center crown projects above both wings; bottom projects below. Require
        # short arcs rising/falling toward the center rather than two extra lines.
        for y,sign in [(228,-1),(266,1)]:
            for side in [-1,1]:
                t=np.arange(1,18); x=105+t*side
                mid=y-sign*np.rint((t/17)**2*9).astype(int)
                if max(np.mean(dy[mid+off,x] >= 18) for off in range(-3,4))<.73: return False
        return True
    def mana_panel():
        # Connected foreground substantially enclosed by a quiet box; retain
        # bounds, not the pip's color or shape, and require both flanking fields.
        field=a[189:269,24:186]; left=field[:, :44]; right=field[:,-44:]; bg=np.median(np.vstack([left.reshape(-1,3),right.reshape(-1,3)]),axis=0)
        if max(np.percentile(np.max(abs(z-bg),axis=2),90) for z in (left,right))>31: return False
        mask=(np.max(abs(field-bg),axis=2)>32).astype('uint8'); mask=cv2.morphologyEx(mask,cv2.MORPH_CLOSE,np.ones((3,3),'uint8'))
        _,_,stats,_=cv2.connectedComponentsWithStats(mask)
        return any(44<=x<=72 and 84<=x+w<=123 and 23<=w<=78 and 30<=h<=76 and y>=0 and 55<=y+h<=79 and 300<=area<=3300 for x,y,w,h,area in stats[1:])
    header=paired(32,4); low=paired(240,4) and paired(257,4); mid=paired(165,4) and paired(182,4) and paired(272,3)
    ev=dict(header=header,curved=[round(float(v),2) for v in curves],straight=[round(float(v),2) for v in straight],low_wings=low,crown=medallion(),box=mid,mana=mana_panel())
    full=header and low and ev['crown'] and min(curves)>=.7 and all(c>s+.12 for c,s in zip(curves,straight))
    reg=header and mid and ev['mana'] and min(straight)>=.75 and all(s>c+.12 for c,s in zip(curves,straight))
    return ('full' if full and not reg else 'regular' if reg and not full else None),ev
