"""Real psql, fictional request, isolated schema, no production data."""
import os
import subprocess
import sys
import uuid

schema = "queue_" + uuid.uuid4().hex
request = str(uuid.uuid4())
db = os.environ["DATABASE_URL"]
env = dict(os.environ, PGOPTIONS=f"-c search_path={schema}")
def sql(query):
    subprocess.run(["psql", "-Xq", "-v", "ON_ERROR_STOP=1", db], input=query, text=True, check=True,env=env)

def queue(*args, message="", fail=False):
    run = subprocess.run([sys.executable,"-B","scripts/support_queue.py",*args],
                         env=env, text=True, input=message, capture_output=True)
    assert (run.returncode != 0) == fail, run.stderr
    return run.stdout

sql(f"CREATE SCHEMA {schema}")
try:
    sql(f"""CREATE TABLE helpdesk_requests (
        id uuid PRIMARY KEY, status text, topic text, created_at timestamptz default now(),
        message text, reply text, replied_at timestamptz);
        INSERT INTO helpdesk_requests(id,status,topic,message)
        VALUES ('{request}','open','support','Need help with a sample export.');""")
    assert request in queue("list")
    assert "sample export" in queue("show", "--id", request)
    args = ["reply","--id",request,"--confirm",request]
    response = "Here's how to copy the fictional report."
    queue(*args,message=response)
    queue(*args,message=response)
    queue(*args,message="Different",fail=True)
    assert response in queue("show","--id",request)
    assert request not in queue("list")
    assert request in queue("list","--status","replied")
    print("Operator queue passed")
finally:
    sql(f"DROP SCHEMA {schema} CASCADE")
