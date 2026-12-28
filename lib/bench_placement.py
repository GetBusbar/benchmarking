#!/usr/bin/env python3
"""Choose from current AWS on-demand prices without changing the benchmark hardware."""
import datetime
from decimal import Decimal
import re

# Service Quotas L-1216C47A, "Running On-Demand Standard (A, C, D, H, I, M, R, T, Z) instances"; im and is are I.
STANDARD_FAMILIES={'a','c','d','h','i','im','is','m','r','t','z'}


def products(pricing, service, filters):
    import json
    for page in pricing.get_paginator('get_products').paginate(ServiceCode=service, Filters=[{'Type':'TERM_MATCH','Field':k,'Value':v} for k,v in filters.items()]):
        for raw in page['PriceList']:
            yield json.loads(raw)


def price(product, unit):
    prices=[]
    for term in product['terms'].get('OnDemand',{}).values():
        for dimension in term['priceDimensions'].values():
            if dimension['unit']==unit and 'USD' in dimension['pricePerUnit']:
                prices.append(Decimal(dimension['pricePerUnit']['USD']))
    return min(prices) if prices else None


def live_prices(sdk, instance_type='m7g.4xlarge', disk_gb=200):  # run-on-ec2.sh attaches 200 GB
    pricing=sdk.client('pricing',region_name='us-east-1')  # API endpoint, not placement.
    enabled={r['RegionName'] for r in sdk.client('ec2').describe_regions()['Regions']}
    storage={}
    for product in products(pricing,'AmazonEC2',{'volumeApiName':'gp3','productFamily':'Storage'}):
        region=product['product']['attributes'].get('regionCode'); amount=price(product,'GB-Mo')
        if region in enabled and amount is not None: storage[region]=amount
    ipv4={}
    for product in products(pricing,'AmazonVPC',{'group':'VPCPublicIPv4Address'}):
        attributes=product['product']['attributes']; region=attributes.get('regionCode')
        if 'InUse' not in attributes.get('usagetype',''):continue
        amount=price(product,'Hrs')
        if region in enabled and amount is not None:ipv4[region]=amount
    rows=[]
    for product in products(pricing,'AmazonEC2',{'instanceType':instance_type,'operatingSystem':'Linux','tenancy':'Shared','preInstalledSw':'NA','capacitystatus':'Used'}):
        attrs=product['product']['attributes']; region=attrs.get('regionCode'); amount=price(product,'Hrs')
        if region not in enabled or amount is None:continue
        if region not in storage or region not in ipv4:
            continue  # Unknown costs are never silently treated as free.
        total=amount+storage[region]*Decimal(disk_gb)/Decimal(730)+ipv4[region]
        rows.append({'region':region,'instance_type':instance_type,'instance_hour_usd':float(amount),'gp3_gb_month_usd':float(storage[region]),'ipv4_hour_usd':float(ipv4[region]),'estimated_hour_usd':float(total),'disk_gb':disk_gb,'checked_at':datetime.datetime.now(datetime.timezone.utc).isoformat(),'source':'AWS Price List Query API','excludes':'taxes and variable data transfer; gp3 monthly rate converted using 730 hours'})
    if not rows:raise ValueError('No complete live compute/storage/IPv4 price found for enabled regions')
    return sorted(rows,key=lambda r:(r['estimated_hour_usd'],r['region']))


def capacity(sdk, region, instance_type, needs_vpc=True):
    """Boxes that fit in a region now. needs_vpc=False when the network already exists: its VPC is not a shortage."""
    ec2=sdk.client('ec2',region_name=region)
    if needs_vpc:
        network_quota=sdk.client('service-quotas',region_name=region).get_service_quota(ServiceCode='vpc',QuotaCode='L-F678F1CE')['Quota']['Value']
        if len(ec2.describe_vpcs()['Vpcs']) >= network_quota:
            return {'slots':0,'reason':'regional VPC quota exhausted'}
    zones=ec2.describe_instance_type_offerings(LocationType='availability-zone',Filters=[{'Name':'instance-type','Values':[instance_type]}])['InstanceTypeOfferings']
    if not zones:return {'slots':0,'reason':'instance type unavailable'}
    quota=sdk.client('service-quotas',region_name=region).get_service_quota(ServiceCode='ec2',QuotaCode='L-1216C47A')['Quota']['Value']
    active=ec2.describe_instances(Filters=[{'Name':'instance-state-name','Values':['pending','running']}])
    types=[i['InstanceType'] for r in active['Reservations'] for i in r['Instances'] if i.get('InstanceLifecycle')!='spot']
    types=[t for t in types if re.match('[a-z]*',t)[0] in STANDARD_FAMILIES]
    cores={}
    if types:
        cores={t['InstanceType']:t['VCpuInfo']['DefaultVCpus'] for t in ec2.describe_instance_types(InstanceTypes=list(set(types)))['InstanceTypes']}
    vcpus=ec2.describe_instance_types(InstanceTypes=[instance_type])['InstanceTypes'][0]['VCpuInfo']['DefaultVCpus']
    return {'slots':max(0,int((quota-sum(cores[t] for t in types))//vcpus)),'zone':sorted(z['Location'] for z in zones)[0],'quota_vcpus':quota}


def pick_next_region(prices, capacities, exclude_regions=(), min_slots=1):
    """Pick the cheapest reachable region with >= min_slots, preferring regions not in exclude_regions.

    Only falls back to an already-tried region in exclude_regions when all reachable regions with
    sufficient slots have been exhausted.
    """
    excluded = set(exclude_regions or ())
    fresh = [p for p in prices if p['region'] not in excluded and capacities.get(p['region'], {}).get('slots', 0) >= min_slots]
    if fresh:
        return fresh[0]
    fallback = [p for p in prices if p['region'] in excluded and capacities.get(p['region'], {}).get('slots', 0) >= min_slots]
    if fallback:
        return fallback[0]
    raise ValueError('No priced region has quota for the requested boxes')


def select(gateways, prices, capacities, mode, exclude_regions=()):
    excluded = set(exclude_regions or ())
    preferred_prices = [p for p in prices if p['region'] not in excluded]
    fallback_prices = [p for p in prices if p['region'] in excluded]
    ordered_prices = preferred_prices + fallback_prices
    remaining={region:data['slots'] for region,data in capacities.items()}
    if mode=='same-region':
        eligible=next((p for p in ordered_prices if remaining.get(p['region'],0)>=len(gateways)),None)
        if eligible is None:raise ValueError('No priced region has quota for the complete field')
        ordered_prices=[eligible]
    assignments=[]
    for gateway in gateways:
        best=next((p for p in ordered_prices if remaining.get(p['region'],0)>0),None)
        if best is None:raise ValueError('Insufficient eligible on-demand quota for the field')
        remaining[best['region']]-=1
        assignments.append({**best,'gateway':gateway,'zone':capacities[best['region']]['zone'],'placement_mode':mode})
    return assignments
