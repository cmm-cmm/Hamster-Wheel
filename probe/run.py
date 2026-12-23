import subprocess, sys, os, time
php=sys.argv[1]; here=os.path.dirname(os.path.abspath(__file__))
def start(opts,f):
    a=[php]
    for o in opts: a+=['-d',o]
    p=subprocess.Popen(a+[os.path.join(here,'hold.php'),f],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
    return p,p.stdout.readline().strip()
def stop(p):
    p.stdin.write('\n'); p.stdin.close(); p.wait()
for name,extra in [('validate_timestamps=1 (default)',[]),('validate_timestamps=0',['opcache.validate_timestamps=0']),('jit tracing',['opcache.jit=tracing'])]:
    f=os.path.join(here,'code_%d.php'%len(name)); opts=['opcache.enable_cli=1']+extra
    open(f,'w').write("<?php return 'old';\n"); os.utime(f,(time.time()-7200,)*2)
    a,ra=start(opts,f)
    open(f,'w').write("<?php return 'NEW_CODE';\n"); os.utime(f,(time.time()-3600,)*2)
    b0,rb0=start(opts,f); stop(b0); time.sleep(4)
    b,rb=start(opts,f)          # a new process while the first still lives
    stop(a); c,rc=start(opts,f) # another, as in a rolling replacement
    stop(b); stop(c); d,rd=start(opts,f); stop(d)
    print(f'== {name}\n first          {ra}\n beside it, at once {rb0}\n beside it, 4 s later {rb}\n first gone     {rc}\n all gone before {rd}',flush=True)
