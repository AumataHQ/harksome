"""Compare two MCP paths returning equivalent records on a disposable local database."""
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import time
from uuid import UUID

from watch import rpc


def main():
    if os.environ.get("COMET_BENCHMARK") != "disposable":
        raise SystemExit("Use an isolated local database and set COMET_BENCHMARK=disposable")
    binary = Path(os.environ.get("CARGO_TARGET_DIR","target"))/"debug"/"comet"
    # The caller must point psql and the local service at the same scratch database.
    data = json.loads(subprocess.check_output([binary, "init", "Synthetic benchmark"],
                                             env={**os.environ,"COMET_SEED":"0"}))
    os.environ["COMET_AGENT"] = data["agent_token"]
    w = UUID(data["workspace_id"])
    a = UUID(data["agent_id"])
    me = rpc("identity")
    assert me["workspace_id"] == str(w) and me["external_delivery"] is False
    sql = f"""
    BEGIN;
    INSERT INTO contacts(workspace_id,name,email,company)
      SELECT '{w}','Contact '||n,'demo'||n||'@example.invalid','Team '||(n/5)
      FROM generate_series(1,100000) n;
    INSERT INTO events(workspace_id,actor_id,contact_id,kind,detail)
      SELECT '{w}','{a}',id,'memory.added',jsonb_build_object('category','demo','text','Observation '||n)
      FROM contacts CROSS JOIN generate_series(1,3) n WHERE workspace_id='{w}';
    COMMIT;
    ANALYZE contacts;
    ANALYZE events;
    """
    subprocess.run(["psql","-X","-q","-v","ON_ERROR_STOP=1"],input=sql,text=True,check=True)
    measure()


def measure():
    def via_search(address):
        people=rpc("contact_search",query=address)["contacts"]
        assert len(people)==1
        return rpc("contact_context",id=people[0]["id"])

    def direct(address):
        return rpc("contact_context",email=address)

    samples={via_search:[],direct:[]}
    for i in range(110):
        address=f"demo{10000+i}@example.invalid"
        results=[]
        order=[via_search,direct] if i%2==0 else [direct,via_search]
        for lookup in order:
            start=time.perf_counter_ns()
            result=lookup(address)
            elapsed=(time.perf_counter_ns()-start)/1e6
            results.append(result)
            if i>=10:
                samples[lookup].append(elapsed)
        assert results[0]==results[1] and results[0]["contact"]["email"]==address
        assert len(results[0]["events"])==3
    for lookup,values in samples.items():
        p95=sorted(values)[math.ceil(.95*len(values))-1]
        print(f"{lookup.__name__} n={len(values)} median={statistics.median(values):.2f} ms p95={p95:.2f} ms")


if __name__=="__main__":
    main()
