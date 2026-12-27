#!/usr/bin/env python3
"""Draws the app icon (gold holographic core). Needs rsvg-convert and ImageMagick."""
import math, random, subprocess, tempfile, os
W=1024; C=512
def pt(r,a,tilt,rot):
    x,y=r*math.cos(a), r*math.sin(a)*tilt
    c,s=math.cos(rot),math.sin(rot)
    return C+x*c-y*s, C+x*s+y*c
def path(pts): return 'M'+' L'.join(f'{x:.1f} {y:.1f}' for x,y in pts)
def arc(r,a0,a1,tilt,rot,col,w,op=1):
    n=max(8,int(abs(a1-a0)*60))
    return f'<path d="{path([pt(r,a0+(a1-a0)*i/n,tilt,rot) for i in range(n+1)])}" fill="none" stroke="{col}" stroke-width="{w}" stroke-opacity="{op}" stroke-linecap="round"/>'
def art(seed,tilt,rot,rays,detail):
    R=random.Random(seed); o=[]
    gold=['#ff8400','#ff9d0a','#ffb52e','#d95f00','#ffd477']
    # fine fragmented rings
    for r,dens in [(150,.8),(196,.5),(262,.6),(318,1),(344,.5),(398,.7),(452,.35),(520,.25)]:
        a=R.random()*6.28; end=a+6.283
        while a<end:
            L=R.uniform(.05,.55)
            if R.random()<dens: o.append(arc(r+R.uniform(-4,4),a,min(a+L,end),tilt,rot,R.choice(gold),R.uniform(1.5,6),R.uniform(.45,.95)))
            a+=L+R.uniform(.02,.14)
    # circuit ticks
    for _ in range(int(420*detail)):
        r=R.choice([318,398,452,262])+R.uniform(-10,10); a=R.random()*6.283; d=R.uniform(8,44)
        p=[pt(r,a,tilt,rot),pt(r+d,a,tilt,rot),pt(r+d,a+R.uniform(.02,.09),tilt,rot)]
        o.append(f'<path d="{path(p)}" fill="none" stroke="{R.choice(gold)}" stroke-width="{R.uniform(1,3):.1f}" stroke-opacity="{R.uniform(.25,.75):.2f}"/>')
    # main bright rings
    o+= [arc(318,2.0,6.9,tilt,rot,'#ff9a08',17), arc(318,.95,1.75,tilt,rot,'#ff9a08',9,.8), arc(338,3.3,4.9,tilt,rot,'#ffc45a',5)]
    # filaments from the core
    for k in range(rays):
        a=-1.75+k*6.283/rays+R.uniform(-.22,.22); far=R.uniform(400,640)
        for j in range(3):
            b=a+R.uniform(-.045,.045)
            x1,y1=pt(100,a,tilt,rot); x2,y2=pt(far*R.uniform(.8,1.05),b,.88,rot)
            o.append(f'<path d="M{x1:.1f} {y1:.1f} L{x2:.1f} {y2:.1f}" stroke="{R.choice(gold)}" stroke-width="{4 if j==0 else 1.6}" stroke-opacity="{.95 if j==0 else .55}"/>')
    # sparks
    for _ in range(int(520*detail)):
        r=abs(R.gauss(250,120))+60; a=R.random()*6.283; x,y=pt(r,a,tilt,rot)
        o.append(f'<circle cx="{x+R.gauss(0,12):.1f}" cy="{y+R.gauss(0,12):.1f}" r="{R.choice([1.5,2,2.5,3,3,4,6]) }" fill="{R.choice(gold)}" fill-opacity="{R.uniform(.35,1):.2f}"/>')
    # core
    o+= [arc(108,0,6.284,tilt**.5,rot,'#ff9a08',22), arc(78,0,6.284,tilt**.5,rot,'#ffd07a',11), arc(52,0,6.284,tilt**.5,rot,'#ff9a14',5),
         arc(108,.5,2.1,tilt**.5,rot,'#fffbd0',22)]
    o.append(f'<ellipse cx="512" cy="512" rx="46" ry="{46*tilt**.5:.0f}" transform="rotate({math.degrees(rot):.1f} 512 512)" fill="#160700"/>')
    for _ in range(26):
        x,y=pt(R.uniform(150,500),R.random()*6.283,tilt,rot)
        o.append(f'<circle cx="{x:.0f}" cy="{y:.0f}" r="{R.uniform(7,17):.0f}" fill="#ff9d0a" fill-opacity="{R.uniform(.12,.34):.2f}"/>')
    return ''.join(o)
def render(out,tmp,**kw):
    name=os.path.join(tmp,'icon')
    open(name+'.svg','w').write(f'<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024">{art(**kw)}</svg>')
    subprocess.run(['rsvg-convert',name+'.svg','-o',name+'-fg.png'],check=True)
    fg=name+'-fg.png'
    # bloom: screen blurred copies of the line art over a warm dark backdrop
    subprocess.run(['magick','-size','1024x1024','radial-gradient:#3d1d04-#050302',
      '(',fg,'-background','black','-flatten','-resize','25%','-blur','0x14','-resize','400%','-evaluate','multiply','1.5',')','-compose','screen','-composite',
      '(',fg,'-background','black','-flatten','-blur','0x9',')','-composite',
      '(',fg,'-background','black','-flatten',')','-composite',
      '(','-size','1024x1024','xc:white','-fill','#2a2a2a','-draw',f"translate 512,512 rotate {math.degrees(kw['rot']):.1f} ellipse 0,0 44,{44*kw['tilt']**.5:.0f} 0,360",'-blur','0x3',')','-compose','multiply','-composite',
      '-channel','G','-evaluate','multiply','0.91','+channel','PNG24:'+out],check=True)
out=os.path.join(os.path.dirname(os.path.abspath(__file__)),'../LiosApp/Assets.xcassets/AppIcon.appiconset')
with tempfile.TemporaryDirectory() as tmp:
    render(out+'/AppIcon.png',tmp,seed=4,tilt=1.0,rot=0,rays=8,detail=1)
subprocess.run(['magick',out+'/AppIcon.png','-colorspace','Gray','-level','0,85%',out+'/AppIcon-tinted.png'],check=True)
