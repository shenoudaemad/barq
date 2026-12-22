import os, random, time, sys
from concurrent.futures import ThreadPoolExecutor

BASE = "/tmp/bench/tree"
N_PROJECTS, N_SUB, N_FILES = 200, 10, 100   # 200 * 10 * 100 = 200,000 files
random.seed(42)

words = ["report","invoice","config","main","index","backup","screenshot","notes","summary","budget",
         "draft","final","archive","export","import","data","image","photo","video","song","letter",
         "contract","proposal","design","layout","logo","banner","test","spec","model","script","tool",
         "parser","engine","server","client","worker","queue","cache","router","handler","utils","helper",
         "readme","license","changelog","makefile","dockerfile","schema","migration","fixture","sample"]
exts = ["txt","pdf","jpg","png","rs","py","js","ts","toml","md","json","log","csv","zip","mp4","docx","html","css","yaml","db"]
sizes = [(0, 0.10), (1024, 0.30), (100*1024, 0.30), (1024*1024, 0.20), (5*1024*1024, 0.08), (30*1024*1024, 0.02)]
now = int(time.time())
year = 365*86400

def pick_size():
    r = random.random(); acc = 0
    for val, w in sizes:
        acc += w
        if r <= acc: return int(val * random.uniform(0.4, 1.6)) if val else 0
    return 2048

def make_file(args):
    d, i = args
    w1, w2 = random.choice(words), random.choice(words)
    ext = random.choice(exts)
    style = random.random()
    if style < 0.25:
        name = f"{w1}_{i:05d}.{ext}"
    elif style < 0.5:
        name = f"{w1}_{w2}_{i:04d}.{ext}"
    elif style < 0.7:
        name = f"IMG_{random.randint(1000,9999)}.{ext}"
    elif style < 0.85:
        name = f"log_{random.randint(2023,2026)}-{random.randint(1,12):02d}-{random.randint(1,28):02d}_{i:04d}.txt"
    else:
        name = f"{w1.capitalize()}{w2.capitalize()}{i:03d}.{ext}"
    p = os.path.join(d, name)
    try:
        with open(p, "wb") as f:
            f.truncate(pick_size())
        t = now - random.randint(0, 3*year)
        os.utime(p, (t, t))
    except FileExistsError:
        pass

dirs = []
for pi in range(N_PROJECTS):
    proj = os.path.join(BASE, f"{random.choice(words)}-{pi:03d}")
    for si in range(N_SUB):
        d = os.path.join(proj, f"{random.choice(words)}_{si:02d}")
        os.makedirs(d, exist_ok=True)
        dirs.append(d)

t0 = time.time()
tasks = [(d, i) for d in dirs for i in range(N_FILES)]
with ThreadPoolExecutor(max_workers=16) as ex:
    for n, _ in enumerate(ex.map(make_file, tasks, chunksize=500)):
        if n % 50000 == 0:
            print(f"{n} files in {time.time()-t0:.1f}s", flush=True)
print(f"created {len(tasks)} files in {time.time()-t0:.1f}s")
