#!/usr/bin/env python3
"""Run a pinned benchmark field with live-priced placement and owned networks.

Placement modes:
  same-region / cheapest   one fresh box per gateway (the published method).
  per-cell                 one fresh box per measured cell, in batches that fit the regional vCPU
                           quota (read from Service Quotas at runtime, less a safety margin). Each
                           gateway's cells are merged into one snapshot (lib/merge_cells.py).
                           See docs/per-cell-boxes.md.

Candidate check (per-cell only): --candidate-image runs the named --cells of ONE gateway with an
overridden image on the pinned instrument and writes to results/candidates/, never results/snapshots/,
with a comparison report against the published result (lib/candidate_report.py).

--dry-run prints the per-cell batch schedule, wall time and cost and launches nothing. With
--quota-vcpus and --hour-usd it makes no AWS call at all.
"""
import argparse
import contextlib
import datetime
import functools
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

ROOT=Path(__file__).resolve().parent
sys.path.insert(0,str(ROOT/'lib'))
from bench_network import NetworkInUse, create, cleanup, save
import per_cell
import merge_cells

INSTANCE_TYPE='m7g.4xlarge'
BQ_RC_REPLACE=75
RC_KEPT=77  # run-on-ec2.sh: its only failures are boxes it left up, because they may hold a finished result
DEFAULT_QUALIFY_BAND_PCT=8.0


def aws():
    from aws_sdk import session, verify_account
    from bench_placement import live_prices, capacity, select
    return session, verify_account, live_prices, capacity, select


def choose_region(prices, capacities, exclude_regions=(), min_slots=1):
    """Pick the cheapest reachable region, excluding regions that already failed box_qualify."""
    from bench_placement import pick_next_region
    return pick_next_region(prices, capacities, exclude_regions=exclude_regions, min_slots=min_slots)


def box_budget(quota_vcpus, in_use_vcpus, margin_vcpus, cap=None):
    """Concurrent boxes that fit: (quota - running on-demand vCPUs - safety margin) / 16, capped."""
    boxes=int(max(0,quota_vcpus-in_use_vcpus-margin_vcpus)//per_cell.VCPUS_PER_BOX)
    return min(boxes,cap) if cap else boxes


def field_units(gateways, cells=None):
    units=[]
    for g in gateways:
        units+=per_cell.units_for(g,per_cell.load_manifest(ROOT,g),cells)
    timings={g:per_cell.previous_timings(ROOT,g) for g in gateways}
    return per_cell.estimate(units,timings)


def launch_region(sdk, region):
    client=sdk.client('ec2',region_name=region)
    ami=os.environ.get('BENCH_AMI_ID','').strip()
    if not ami:
        parameter='/aws/service/canonical/ubuntu/server/24.04/stable/current/arm64/hvm/ebs-gp3/ami-id'
        ami=sdk.client('ssm',region_name=region).get_parameter(Name=parameter)['Parameter']['Value']
    image=client.describe_images(ImageIds=[ami])['Images'][0]
    return client,{'ami_id':ami,'name':image['Name'],'owner_id':image['OwnerId']}


def shared_network(zone):
    vpc_id=os.environ.get('BENCH_VPC_ID','').strip()
    subnet_id=os.environ.get('BENCH_SUBNET_ID','').strip()
    if bool(vpc_id) != bool(subnet_id):
        raise ValueError('BENCH_VPC_ID and BENCH_SUBNET_ID must be set together')
    if vpc_id:
        return {'vpc_id':vpc_id,'subnet_id':subnet_id,'zone':zone,'shared':True}
    return None


def needs_vpc():
    """Whether this run creates its own VPC, so the regional VPC quota applies."""
    return not os.environ.get('BENCH_VPC_ID','').strip()


def source_commit():
    """The tree every box of this run fetches: the operator's BENCH_COMMIT, else HEAD as it is now."""
    return os.environ.get('BENCH_COMMIT','').strip() or subprocess.check_output(['git','-C',str(ROOT),'rev-parse','HEAD'],text=True).strip()


def main():
    parser=argparse.ArgumentParser(description=__doc__,formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('gateways',nargs='*')
    parser.add_argument('--placement',choices=['same-region','cheapest','per-cell'],default='same-region')
    parser.add_argument('--region',help='Optional explicit region; otherwise choose from current prices')
    parser.add_argument('--exclude-regions',help='Comma-separated regions to avoid (e.g. regions that failed box_qualify on earlier attempts)')
    parser.add_argument('--state-dir',type=Path,help='Private directory outside the source tree for logs and SSH keys (required unless --dry-run)')
    parser.add_argument('--rig-dir',type=Path,help='Prebuilt rig (required unless --dry-run)')
    parser.add_argument('--plan-only',action='store_true')
    parser.add_argument('--qualify-band-pct',type=float,help='Box qualification floor: refuse a box whose median of 3 windows is more than X%% below the calibration (default and maximum: 8). The ceiling is a fixed +30%%')
    parser.add_argument('--qualify-retries',type=int,default=1,help='Per-cell placement only: max attempts on fail-fast box qualification reject; a retry moves to another AWS region and buys only the cells not measured yet (default 1)')
    per=parser.add_argument_group('per-cell placement')
    per.add_argument('--cells',help='Comma-separated ingress>egress cells of a candidate check (needs --candidate-image); a field runs every measured cell')
    per.add_argument('--candidate-image',help='Candidate check: gateway image ref, or docker-archive:<path> from `docker save`')
    per.add_argument('--quota-margin-vcpus',type=float,default=32,help='vCPUs of the quota left unused (default 32 = two boxes)')
    per.add_argument('--max-boxes',type=int,help='Cap concurrent boxes below what the quota allows')
    per.add_argument('--dry-run',action='store_true',help='Print the batch schedule, wall time and cost; launch nothing')
    per.add_argument('--quota-vcpus',type=float,help='Dry-run only: assume this vCPU quota (nothing in use) instead of reading Service Quotas')
    per.add_argument('--hour-usd',type=float,help='Dry-run only: assume this per-box hourly price instead of the Price List API')
    args=parser.parse_args()
    if args.placement!='per-cell' and (args.cells or args.candidate_image or args.dry_run):
        parser.error('--cells, --candidate-image and --dry-run need --placement per-cell')
    if args.cells and not args.candidate_image:
        parser.error('--cells needs --candidate-image: a partial grid is never merged into results/snapshots/. Drop --cells to run the whole grid, or re-measure one published cell with OTB_CELLS=<cells> ./run-on-ec2.sh <gateway>')
    if args.qualify_retries>1 and args.placement!='per-cell':
        parser.error('--qualify-retries needs --placement per-cell; the other placements stop at the first qualification reject')
    if (args.quota_vcpus or args.hour_usd) and not args.dry_run:
        parser.error('--quota-vcpus/--hour-usd are dry-run assumptions; a live run reads quota and prices from AWS')
    if args.qualify_band_pct is not None and not 0<args.qualify_band_pct<=DEFAULT_QUALIFY_BAND_PCT:
        parser.error(f'--qualify-band-pct must be in (0, {DEFAULT_QUALIFY_BAND_PCT:g}]: site/publish-results.py refuses a box further below its calibration')
    if args.qualify_retries < 1:
        parser.error('--qualify-retries must be >= 1')
    if args.qualify_retries>1 and any(os.environ.get(v,'').strip() for v in ('BENCH_VPC_ID','BENCH_AMI_ID')):
        parser.error('--qualify-retries moves to another region, where BENCH_VPC_ID and BENCH_AMI_ID do not exist; unset them or drop --qualify-retries')
    gateways=args.gateways or sorted(p.parent.name for p in (ROOT/'gateways').glob('*/definition.json'))
    if not gateways or any(not (ROOT/'gateways'/g/'definition.json').is_file() for g in gateways):parser.error('Unknown gateway')
    cells=[c.strip() for c in args.cells.split(',') if c.strip()] if args.cells else None
    if args.candidate_image and (len(gateways)!=1 or not cells):
        parser.error('a candidate check names exactly one gateway and its --cells')
    if args.candidate_image and not args.candidate_image.startswith('docker-archive:'):
        ref=args.candidate_image
        if '@sha256:' not in ref:print(f'note: {ref} is not digest-pinned; the box records the digest it actually pulled',file=sys.stderr)
    if not args.dry_run and (args.state_dir is None or args.rig_dir is None):
        parser.error('--state-dir and --rig-dir are required unless --dry-run')
    if args.placement=='per-cell':
        return per_cell_field(args,gateways,cells)
    return per_gateway_field(args,gateways)


def per_gateway_field(args, gateways):
    session,verify_account,live_prices,capacity,select=aws()
    directory=args.state_dir.resolve()
    if directory==ROOT or ROOT in directory.parents:raise SystemExit('state-dir must be outside the source tree')
    directory.mkdir(parents=True,exist_ok=True)
    sdk=session(args.region or os.environ.get('OTB_AWS_REGION') or 'us-east-1');verify_account(sdk)
    exclude_regions=[r.strip() for r in (args.exclude_regions or '').split(',') if r.strip()]
    prices=live_prices(sdk)
    if args.region:prices=[p for p in prices if p['region']==args.region]
    capacities={}
    # Query only as many cheapest eligible regions as needed to fit this field.
    ordered_probe=[p for p in prices if p['region'] not in set(exclude_regions)]+[p for p in prices if p['region'] in set(exclude_regions)]
    for row in ordered_probe:
        try:capacities[row['region']]=capacity(sdk,row['region'],row['instance_type'],needs_vpc=needs_vpc())
        except Exception as exc:
            print(f"Region {row['region']} unavailable for placement: {exc}",file=sys.stderr,flush=True)
            continue
        if capacities[row['region']].get('reason'):
            print(f"Region {row['region']} unavailable for placement: {capacities[row['region']]['reason']}",file=sys.stderr,flush=True)
        slots=[v['slots'] for k,v in capacities.items() if k not in set(exclude_regions)]
        if (max(slots,default=0) if args.placement=='same-region' else sum(slots))>=len(gateways):break
    assignments=select(gateways,prices,capacities,args.placement,exclude_regions=exclude_regions)
    stamp=datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    run_id='otb-'+stamp
    commit=source_commit()
    plan={'run_id':run_id,'source_commit':commit,'engine_commit':(args.rig_dir/'engine-commit').read_text().strip(),'placement':args.placement,'assignments':assignments}
    save(directory/'plan.json',plan)
    for a in assignments:print(f"{a['gateway']}: {a['region']} {a['zone']} {a['instance_type']} estimated ${a['estimated_hour_usd']:.4f}/hour",flush=True)
    if args.plan_only:return 0
    networks={};children=[];images={};kept_in=set()
    install_interrupt()
    try:
        regions=sorted({a['region'] for a in assignments})
        for region in regions:
            group=[a for a in assignments if a['region']==region]
            client,image=launch_region(sdk,region)
            if images and image['name'] not in {v['name'] for v in images.values()}:
                raise ValueError('Regional Ubuntu image builds differ; refusing to mix operating systems in the field')
            images[region]=image
            plan['images']=images;save(directory/'plan.json',plan)
            journal=directory/f'network-{region}.json'
            pre=shared_network(group[0]['zone'])
            if pre:
                state=pre;save(journal,state)
            else:
                state=create(client,run_id,group[0]['zone'],journal);networks[region]=(client,state,journal)
            env=child_env(args,directory/region,region,image['ami_id'],state,run_id+'-'+region,commit)
            log=(directory/f'run-{region}.log').open('w')
            # Own session: a terminal Ctrl-C reaches only this orchestrator, which then
            # signals the child exactly once below.
            child=subprocess.Popen(['bash',str(ROOT/'run-on-ec2.sh'),*[a['gateway'] for a in group]],env=env,cwd=ROOT,stdout=log,stderr=subprocess.STDOUT,start_new_session=True)
            log.close();children.append(child)
        failed=0;qualify_failed=0
        for region,child in zip(regions,children):
            rc=child.wait()
            if rc!=0:
                failed+=1
                if left_a_box(rc,directory/f'run-{region}.log'):kept_in.add(region)
                if rc==BQ_RC_REPLACE:qualify_failed+=1
        if failed and qualify_failed==failed and not kept_in:return BQ_RC_REPLACE
        return 1 if failed else 0
    finally:
        with signals_ignored():
            stop_children(children)
            cleanup_networks(networks,kept_in)


def install_interrupt():
    signals=[signal.SIGTERM,signal.SIGINT]
    # nohup starts a field with SIGHUP ignored on purpose; leave that alone.
    if signal.getsignal(signal.SIGHUP)!=signal.SIG_IGN:signals.append(signal.SIGHUP)
    def interrupt(signum,frame):
        # Send exactly one signal in finally: a second TERM can interrupt the
        # shell's teardown trap while its instances are still billing. Later
        # signals are ignored so a repeated Ctrl-C cannot skip network cleanup.
        for s in signals:signal.signal(s,signal.SIG_IGN)
        raise KeyboardInterrupt
    for s in signals:signal.signal(s,interrupt)


@contextlib.contextmanager
def signals_ignored():
    """For the cleanup: a first Ctrl-C that lands in it must not leave boxes or networks behind."""
    previous={s:signal.signal(s,signal.SIG_IGN) for s in (signal.SIGTERM,signal.SIGINT,signal.SIGHUP)}
    try:yield
    finally:
        for s,handler in previous.items():signal.signal(s,handler)


def child_env(args, state_dir, region, ami, network, run_id, commit, extra=None):
    env={**os.environ,'OTB_AWS_REGION':region,'AWS_DEFAULT_REGION':region,'BENCH_AMI_ID':ami,'BENCH_VPC_ID':network['vpc_id'],'BENCH_SUBNET_ID':network['subnet_id'],'BENCH_STATE_DIR':str(state_dir),'BENCH_RIG_DIR':str(args.rig_dir.resolve()),'RUN_ID':run_id,'BENCH_COMMIT':commit,'PUBLISH':'0'}
    # run-on-ec2.sh rebuilds a key pair its state dir does not hold, so a shared name locks a concurrent run out of its boxes.
    if not env.get('BENCH_KEY_NAME'):
        env['BENCH_KEY_NAME']='gateway-bench-'+run_id
    if args.qualify_band_pct is not None:
        env['BENCH_QUALIFY_BAND_PCT']=f'{args.qualify_band_pct:g}'
    elif 'BENCH_QUALIFY_BAND_PCT' not in env:
        env['BENCH_QUALIFY_BAND_PCT']=f'{DEFAULT_QUALIFY_BAND_PCT:g}'
    env.update(extra or {})
    return env


def stop_children(children):
    live=[child for child in children if child.poll() is None]
    # Signal every child before waiting: one teardown takes minutes, and the other regions keep billing.
    for child in live:child.send_signal(signal.SIGTERM)
    for child in live:child.wait()


def left_a_box(rc, log):
    """Whether a failed run-on-ec2.sh kept a box up. Its exit code says so only if nothing else went wrong."""
    return rc==RC_KEPT or 'KEPT RUNNING: ' in log.read_text(errors='replace')


def cleanup_networks(networks, kept_in=()):
    """`kept_in`: the regions where run-on-ec2.sh kept a box, so that its network has to stay."""
    errors=[]
    for region,(client,state,journal) in networks.items():
        try:cleanup(client,state,journal)
        except Exception as exc:
            if region in kept_in and isinstance(exc,NetworkInUse):
                # A name of its own: the next run with this state dir reuses the plain journal name.
                journal=journal.with_name(f"network-{region}-{state['vpc_id']}.json");save(journal,state)
                print(f"NETWORK RETAINED: {state['vpc_id']} in {region}, for the kept box. {exc}. "
                      f"{journal.parent}/run-{region}*.log has the KEPT RUNNING line that says how to rescue its result, and the security group to delete once it is gone. "
                      f"After that, remove the network: python3 {ROOT}/lib/bench_network.py {journal}",file=sys.stderr,flush=True)
                continue
            errors.append(f'{region}: {exc}; retain journal {journal}')
    if errors:raise RuntimeError('Network cleanup incomplete: '+'; '.join(errors))


def probe_per_cell_region(sdk, prices, capacity_fn, explicit_region=None, exclude_regions=(), margin_vcpus=32, max_boxes_cap=None):
    """Select the cheapest reachable region with >=1 box slot, excluding already-failed regions first."""
    candidates=[p for p in prices if p['region']==explicit_region] if explicit_region else list(prices)
    excluded=set(exclude_regions or ())
    ordered=[p for p in candidates if p['region'] not in excluded]+[p for p in candidates if p['region'] in excluded]
    capacities={}
    for row in ordered:
        reg=row['region']
        try:
            cap=capacity_fn(sdk,reg,INSTANCE_TYPE)
        except Exception as exc:
            print(f'Region {reg} unavailable for placement: {exc}',file=sys.stderr,flush=True)
            continue
        if cap.get('reason'):
            print(f"Region {reg} unavailable for placement: {cap['reason']}",file=sys.stderr,flush=True)
            continue
        quota=cap.get('quota_vcpus',0)
        in_use=quota-cap['slots']*per_cell.VCPUS_PER_BOX if 'quota_vcpus' in cap else quota
        if box_budget(quota,in_use,margin_vcpus,max_boxes_cap)>=1:
            capacities[reg]=cap
            if reg not in excluded:
                break
    row=choose_region(candidates,capacities,exclude_regions=excluded,min_slots=1)
    cap=capacities[row['region']]
    quota=cap.get('quota_vcpus',0)
    in_use=quota-cap['slots']*per_cell.VCPUS_PER_BOX if 'quota_vcpus' in cap else quota
    return row,cap,quota,in_use


def per_cell_field(args, gateways, cells):
    units=field_units(gateways,cells)
    if not units:raise SystemExit('No measurable cell selected')
    sdk=None;prices=[];capacity_fn=None
    exclude_regions=[r.strip() for r in (getattr(args,'exclude_regions',None) or '').split(',') if r.strip()]
    if args.dry_run and args.quota_vcpus is not None:
        quota,in_use,region,hour=args.quota_vcpus,0.0,args.region or '(assumed)',args.hour_usd
    else:
        session,verify_account,live_prices,capacity_fn,_=aws()
        if not needs_vpc():capacity_fn=functools.partial(capacity_fn,needs_vpc=False)
        sdk=session(args.region or os.environ.get('OTB_AWS_REGION') or 'us-east-1');verify_account(sdk)
        prices=live_prices(sdk)
        if not prices:raise SystemExit('No priced region')
        row,cap,quota,in_use=probe_per_cell_region(
            sdk,prices,capacity_fn,
            explicit_region=args.region,
            exclude_regions=exclude_regions,
            margin_vcpus=args.quota_margin_vcpus,
            max_boxes_cap=args.max_boxes,
        )
        region=row['region']
        hour=args.hour_usd if args.hour_usd is not None else row['estimated_hour_usd']
    max_boxes=box_budget(quota,in_use,args.quota_margin_vcpus,args.max_boxes)
    batches=per_cell.schedule(units,max_boxes) if max_boxes else []
    if not batches:raise SystemExit(f'No box fits: quota {quota:g} vCPUs, {in_use:g} in use, margin {args.quota_margin_vcpus:g}')
    summary=per_cell.plan_summary(batches,hour)
    print(f'region {region}; {in_use:g} vCPUs already in use; margin {args.quota_margin_vcpus:g}')
    print(per_cell.format_summary(summary,max_boxes,quota))
    if args.candidate_image:print(f'candidate check: {gateways[0]} {", ".join(cells)} with image {args.candidate_image} -> results/candidates/{gateways[0]}/')
    if args.dry_run or args.plan_only:
        if args.dry_run:
            for b in summary['batches']:
                for u in b['units']:print(f"    batch {b['batch']} {u['gateway']}@{','.join(u['cells'])} ~{u['est_s']/60:.0f} min")
        return 0
    failed_regions=list(exclude_regions)
    args.source_commit=source_commit()  # once, so every batch and retry fetches the same tree
    args.merged=[];args.listings=[];args.failed=False  # over every attempt
    for attempt in range(1,args.qualify_retries+1):
        rc=run_per_cell(args,sdk,region,units,max_boxes,cells,gateways,hour)
        if rc!=BQ_RC_REPLACE or attempt>=args.qualify_retries:
            return rc
        if region not in failed_regions:
            failed_regions.append(region)
        row,cap,quota,in_use=probe_per_cell_region(
            sdk,prices,capacity_fn,
            explicit_region=None,
            exclude_regions=failed_regions,
            margin_vcpus=args.quota_margin_vcpus,
            max_boxes_cap=args.max_boxes,
        )
        next_region=row['region']
        print(f'qualify retry {attempt+1}/{args.qualify_retries}: region {region} failed box_qualify; rotating to {next_region}',file=sys.stderr,flush=True)
        region=next_region
        hour=args.hour_usd if args.hour_usd is not None else row['estimated_hour_usd']
        max_boxes=box_budget(quota,in_use,args.quota_margin_vcpus,args.max_boxes)
    return BQ_RC_REPLACE


def record_merged(snapshot, listing):
    """Put a merged snapshot in the run's completion list and in history at once, so a later abort loses neither."""
    listing.parent.mkdir(parents=True,exist_ok=True)
    with listing.open('a') as out:out.write(f'{snapshot}\n')
    if subprocess.run([sys.executable,str(ROOT/'history'/'append.py'),str(snapshot)]).returncode:
        print(f'WARNING history/append.py failed for {snapshot}',file=sys.stderr)
        return False
    return True


def unit_snapshots(out, unit):
    return sorted((Path(out)/unit['gateway']/per_cell.slug(unit['cells'])).glob(f"result_{unit['gateway']}_*.json"))


def run_per_cell(args, sdk, region, units, max_boxes, cells, gateways, hour):
    from bench_placement import capacity
    directory=args.state_dir.resolve()
    if directory==ROOT or ROOT in directory.parents:raise SystemExit('state-dir must be outside the source tree')
    directory.mkdir(parents=True,exist_ok=True)
    stamp=datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    run_id='otb-'+stamp
    engine=(args.rig_dir/'engine-commit').read_text().strip()
    candidate=args.candidate_image
    if candidate:
        out_root=ROOT/'results'/'candidates'/gateways[0]/run_id
    else:
        out_root=ROOT/'results'/'cells'/run_id
    out_root.mkdir(parents=True,exist_ok=True)
    extra={'BENCH_CELL_OUT':str(out_root)}
    if candidate:
        if candidate.startswith('docker-archive:'):
            archive=Path(candidate[len('docker-archive:'):]).resolve()
            if not archive.is_file():raise SystemExit(f'No such archive: {archive}')
            ref=subprocess.check_output(['tar','-xOf',str(archive),'manifest.json'],text=True)
            tags=(json.loads(ref)[0].get('RepoTags') or [])
            if not tags:raise SystemExit('The archive carries no tag; `docker save <name:tag>` so the box can launch it by name')
            extra.update({'BENCH_CANDIDATE_IMAGE':tags[0],'BENCH_CANDIDATE_ARCHIVE':str(archive)})
        else:
            extra['BENCH_CANDIDATE_IMAGE']=candidate
    plan={'run_id':run_id,'source_commit':args.source_commit,'engine_commit':engine,'placement':'per-cell','region':region,'estimated_hour_usd':hour,'max_boxes':max_boxes,'units':units,'candidate_image':candidate,'qualify_band_pct':args.qualify_band_pct,'batches':[]}
    save(directory/'plan.json',plan)
    networks={};children=[]
    install_interrupt()
    # A qualification retry gets the same units back; the ones an earlier attempt measured carry `out`, and the
    # ones whose box was kept carry `kept`, the log that says how to rescue it.
    done_units=[u for u in units if 'out' in u];remaining=[u for u in units if 'out' not in u and 'kept' not in u]
    listing=ROOT/'results'/'box-qualify'/f'measured-files-{run_id}.txt';kept_box=False
    try:
        client,image=launch_region(sdk,region)
        if any(u['os_image']!=image['name'] for u in done_units):
            raise ValueError('Regional Ubuntu image builds differ; refusing to mix operating systems in the field')
        plan['images']={region:image};save(directory/'plan.json',plan)
        cap=capacity(sdk,region,INSTANCE_TYPE,needs_vpc=needs_vpc())
        if cap.get('reason'):raise RuntimeError(f"{region}: {cap['reason']}")
        zone=cap['zone']
        journal=directory/f'network-{region}.json'
        pre=shared_network(zone)
        if pre:
            state=pre;save(journal,state)
        else:
            state=create(client,run_id,zone,journal);networks[region]=(client,state,journal)
        n=0
        while remaining:
            n+=1
            # Re-read the quota before every batch: other workloads on the account move it.
            cap=capacity(sdk,region,INSTANCE_TYPE,needs_vpc=False)
            if cap.get('reason'):raise RuntimeError(f"batch {n}: {region}: {cap['reason']}")
            quota=cap['quota_vcpus'];in_use=quota-cap['slots']*per_cell.VCPUS_PER_BOX
            slots=box_budget(quota,in_use,args.quota_margin_vcpus,args.max_boxes)
            if slots<1:raise RuntimeError(f'batch {n}: no box fits the quota now ({in_use:g}/{quota:g} vCPUs in use)')
            batch=per_cell.schedule(remaining,slots)[0]
            plan['batches'].append({'batch':n,'units':[f"{u['gateway']}@{','.join(u['cells'])}" for u in batch],'started_at':datetime.datetime.now(datetime.timezone.utc).isoformat()})
            save(directory/'plan.json',plan)
            print(f'batch {n}: {len(batch)} boxes ({len(remaining)-len(batch)} units after it)',flush=True)
            env=child_env(args,directory/region,region,image['ami_id'],state,f'{run_id}-b{n}',args.source_commit,extra)
            batch_log=directory/f'run-{region}-b{n}.log';log=batch_log.open('w')
            child=subprocess.Popen(['bash',str(ROOT/'run-on-ec2.sh'),*[f"{u['gateway']}@{','.join(u['cells'])}" for u in batch]],env=env,cwd=ROOT,stdout=log,stderr=subprocess.STDOUT,start_new_session=True)
            log.close();children=[child]
            rc=child.wait()
            if rc not in (0,RC_KEPT):
                # FIRST FAILED BOX JOB ABORTS THE FIELD (run-on-ec2.sh already stopped its own peers).
                if rc==BQ_RC_REPLACE:
                    kept_box=kept_box or left_a_box(rc,batch_log)
                    print(f'QUALIFY REJECT: batch {n} failed box_qualify in {region} (rc={rc}); see {directory}/run-{region}-b{n}.log.',file=sys.stderr,flush=True)
                    return BQ_RC_REPLACE
                print(f'FIELD ABORT: batch {n} failed (rc={rc}); see {directory}/run-{region}-b{n}.log. No further batch is launched.',file=sys.stderr,flush=True)
                return 1
            batch_ids={id(u) for u in batch}
            if rc==RC_KEPT:
                kept_box=args.failed=True
                for u in batch:
                    if len(unit_snapshots(out_root,u))==1:continue
                    u['kept']=str(batch_log)
                    print(f"KEPT BOX: {u['gateway']}@{','.join(u['cells'])} was not pulled, and its box still runs: it may hold the finished result. Rescue it as the KEPT RUNNING line in {batch_log} says, before the box ends itself. "
                          f"{u['gateway']} is not merged and this unit is not retried; the field goes on.",file=sys.stderr,flush=True)
                batch=[u for u in batch if 'kept' not in u]
            for u in batch:u.update(out=str(out_root),os_image=image['name'])
            done_units+=batch;remaining=[u for u in remaining if id(u) not in batch_ids]
            # Merge every gateway whose units are now all measured.
            for g in sorted({u['gateway'] for u in batch}):
                if any(u['gateway']==g and 'out' not in u for u in units):continue
                target=finish_gateway(g,[u for u in done_units if u['gateway']==g],out_root,run_id,candidate,cells,engine,args)
                if candidate:continue
                args.merged.append(target)
                if str(listing) not in args.listings:args.listings.append(str(listing))
                if not record_merged(target,listing):args.failed=True
        if not candidate:
            print(f"merged {len(args.merged)} gateway snapshot(s); completion list {', '.join(args.listings) or 'none'}")
        for u in units:
            if 'kept' in u:print(f"NOT MERGED: {u['gateway']}, because the box of {','.join(u['cells'])} was kept; see {u['kept']}",file=sys.stderr)
        return 1 if args.failed else 0
    finally:
        with signals_ignored():
            stop_children(children)
            cleanup_networks(networks,{region} if kept_box else ())


def finish_gateway(gateway, units, out_root, run_id, candidate, cells, engine, args):
    pieces=[]
    for u in units:
        found=unit_snapshots(u['out'],u)
        if len(found)!=1:raise RuntimeError(f"{u['out']}/{gateway}/{per_cell.slug(u['cells'])}: expected exactly one snapshot, found {len(found)}")
        pieces.append(merge_cells.load_piece(found[0]))
    expect=None if candidate else merge_cells.full_grid()
    snap=merge_cells.merge(pieces,expect)
    if not candidate:
        target=ROOT/'results'/'snapshots'/merge_cells.output_name(snap)
        if target.exists():raise RuntimeError(f'refusing to overwrite {target}')
        target.write_text(json.dumps(snap,indent=2)+'\n')
        print(f'{gateway}: merged {len(pieces)} boxes -> {target}',flush=True)
        return target
    from qualification_baseline import calibration_file
    calib=calibration_file(ROOT,args.rig_dir.resolve(),engine,'arm64',INSTANCE_TYPE)
    images=[json.loads((Path(u['out'])/gateway/per_cell.slug(u['cells'])/'candidate-image.json').read_text()) for u in units]
    if len({json.dumps(i,sort_keys=True) for i in images})!=1:raise RuntimeError(f'candidate boxes ran different images: {images}')
    snap['candidate']=True
    snap['candidate_check']={'run_id':run_id,'image':images[0],'requested':candidate,'cells':cells,
                             'published_image':per_cell.load_manifest(ROOT,gateway)['launch'].get('image'),
                             'engine_pin':engine,'calibration':calib.name if calib else None,
                             'note':'Candidate check: NOT a published result. Never copy into results/snapshots/.'}
    target=out_root/merge_cells.output_name(snap)
    target.write_text(json.dumps(snap,indent=2)+'\n')
    report=out_root/'report'
    subprocess.run([sys.executable,str(ROOT/'lib'/'candidate_report.py'),str(target),'--out',str(report)],check=True)
    print(f'{gateway}: candidate snapshot {target}\n  report {report}.md / {report}.json',flush=True)
    return target


if __name__=='__main__':
    sys.exit(main())
