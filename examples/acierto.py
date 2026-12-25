"""Compara lo que se oye en la mezcla con lo que se oye en cada pista suelta (salidas de `oido --pasos`).
Uso: acierto.py mezcla bajo acordes melodía"""
import sys
def lee(f):
    r=[]
    for l in open(f):
        p=l.split(); r.append(([float(x) for x in p[1].split(',')],[(int(a),float(b),float(c)) for a,b,c,*_ in (n.split(':') for n in p[2:])]))
    return r
mez,*pis=[lee(f) for f in sys.argv[1:]]
n=min(map(len,[mez,*pis])); cerca=lambda p,ns:any(abs(p-q)<.7 for _,q,_ in ns)
ok=tot=0; por=[[0,0] for _ in pis]
for i in range(n):
    v=[sum((p[j][1] for j in range(max(0,i-3),min(n,i+4))),[]) for p in pis]
    for _,p,_ in mez[i][1]: tot+=1; ok+=any(cerca(p,x) for x in v)
    m=sum((mez[j][1] for j in range(max(0,i-3),min(n,i+4))),[])
    for k,p in enumerate(pis):
        if p[i][1]:
            _,q,_=max(p[i][1],key=lambda x:x[2]); por[k][1]+=1; por[k][0]+=cerca(q,m)
vidas={}
for _,ns in mez[:n]:
    for a,*_ in ns: vidas[a]=vidas.get(a,0)+1
d=sorted(x*256/12000+.085 for x in vidas.values())
c=[len(x[1]) for x in mez[:n]]
print(f"notas de la mezcla que existen en alguna pista: {100*ok/max(tot,1):.0f} % | nota principal de cada pista que se oye en la mezcla:",' '.join(f"{100*a/max(b,1):.0f} %" for a,b in por),f"| duración mediana {d[len(d)//2]:.2f} s, 1 de cada 10 pasa de {d[len(d)*9//10]:.2f} s | a la vez, reparto 0..5:",[round(100*c.count(k)/n) for k in range(6)])
