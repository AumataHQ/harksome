"""Rehearse a local database restore and concurrent MCP reads with fictional data.

Run on an isolated PostgreSQL test cluster via a Unix socket. Creates two temporary
databases, never opens a production URL, and removes only its own test databases.
"""
import concurrent.futures
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import time
from urllib.request import urlopen
from uuid import uuid4


def read_batch(args):
    from watch import rpc
    user, start = args
    os.environ['COMET_AGENT'] = user['agent_token']
    if rpc('identity')['workspace_id'] != user['workspace_id']:
        raise RuntimeError('Unexpected workspace')
    elapsed = []
    for offset in range(30):
        before = time.monotonic()
        row = rpc('contact_context', email=f'test{start+offset}@example.invalid')
        elapsed.append(round((time.monotonic()-before)*1000, 2))
        if user['workspace_id'] not in json.dumps(row):
            raise RuntimeError('Contact context did not match workspace')
    return elapsed


def main():
    import tempfile
    import socket
    if len(sys.argv)!=2 or sys.argv[1]!='--disposable' or not os.environ.get('PGHOST','').startswith('/'):
        raise SystemExit('Provide --disposable and the absolute Unix socket PGHOST of a scratch cluster.')
    if not Path(os.environ['PGHOST']).is_dir() or not os.environ.get('PGPORT','').isdigit():
        raise SystemExit('Specify PGHOST and a numeric PGPORT for temporary PostgreSQL.')
    path=os.environ["PGHOST"]
    if any(c in path for c in ',?&:%# '):
        raise SystemExit('Use a simple local socket path')
    for key in list(os.environ):
        if key.startswith(('COMET_','PG','RAILWAY_','UNIPILE','STRIPE','RESEND')) and key not in ('PGHOST','PGPORT','PGUSER'):
            del os.environ[key]
    os.environ.pop('DATABASE_URL',None)
    scratch='hs_test_'+uuid4().hex[:15]
    target=scratch+'_copy'
    binary=str(Path(os.environ.get('CARGO_TARGET_DIR','target')).absolute()/'debug/comet')
    if not Path(binary).is_file():
        raise SystemExit('Run cargo build --locked first')
    with socket.socket() as sock:
        sock.bind(('127.0.0.1',0))
        port=sock.getsockname()[1]
    os.environ.update(COMET_SEED='0',COMET_PORT=str(port),NO_PROXY='127.0.0.1')
    def uri(db):
        return f"postgresql:///{db}?host={path}&port={os.environ['PGPORT']}"
    def sql(db, query):
        return subprocess.check_output(['psql','-XAtq','-v','ON_ERROR_STOP=1','-d',db],input=query,text=True).strip()
    created=[]
    try:
        for name in (scratch,target):
            subprocess.run(['createdb',name],check=True)
            created.append(name)
        os.environ['DATABASE_URL']=uri(scratch)
        users=[json.loads(subprocess.check_output([binary,'init',f'Sample {n}'])) for n in range(3)]
        for u,count in zip(users,(250000,10000,10000)):
            w=u['workspace_id']
            sql(scratch,f"""INSERT INTO contacts(workspace_id,name,email,company)
            SELECT '{w}', 'Fictional '||n,'test'||n||'@example.invalid','{w}' FROM generate_series(1,{count}) n;
            INSERT INTO events(workspace_id,actor_id,contact_id,kind,detail)
            SELECT '{w}','{u['agent_id']}',id,'memory.added','{{"text":"Sample"}}'::jsonb FROM contacts WHERE workspace_id='{w}';""")
        totals="SELECT workspace_id, count(*),count(distinct email) FROM contacts GROUP BY workspace_id ORDER BY 1; SELECT count(*) FROM events; SELECT count(*) FROM actors;"
        expected=sql(scratch,totals)
        with tempfile.TemporaryDirectory() as td:
            dump=Path(td)/'copy.dump'
            subprocess.run(['pg_dump','-Fc','-f',str(dump),scratch],check=True)
            start=time.monotonic()
            subprocess.run(['pg_restore','--exit-on-error','-d',target,str(dump)],check=True)
            if sql(target,totals)!=expected:
                raise RuntimeError('Restored counts differ')
            print('Restore and counts verified in %.2f seconds' % (time.monotonic()-start),flush=True)
        os.environ['DATABASE_URL']=uri(target)
        sql(target,'ANALYZE contacts; ANALYZE events;')
        server=subprocess.Popen([binary,'serve'])
        try:
            for _ in range(80):
                if server.poll() is not None:
                    raise RuntimeError('Server stopped')
                try:
                    with urlopen(f'http://127.0.0.1:{port}/health',timeout=2) as r:
                        h=json.load(r)
                    if not h['simulation_only'] or h['external_delivery']:
                        raise RuntimeError('Unexpected delivery posture')
                    if h['worker_healthy']:
                        break
                except OSError:
                    pass
                time.sleep(.25)
            else:
                raise RuntimeError('No healthy worker')
            with concurrent.futures.ProcessPoolExecutor(max_workers=6) as pool:
                values=sorted(x for part in pool.map(read_batch,[(u,start)for start in (1,99)for u in users]) for x in part)
            print(f'{len(users)} workspaces, 270000 contacts, 6 clients, {len(values)} exact-email reads, local median {statistics.median(values):.1f} ms, p95 {values[int(len(values)*.95)-1]:.1f} ms')
        finally:
            server.terminate()
            server.wait(timeout=45)
    finally:
        for db in created:
            subprocess.run(['dropdb',db],check=True)


if __name__=='__main__':
    main()
