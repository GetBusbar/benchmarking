import inspect
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
import aws_sdk
import bench_network
from bench_network import cleanup, create
from bench_placement import select, capacity, live_prices
from aws_sdk import expected_account, verify_account

class CloudTests(unittest.TestCase):
    def test_cheapest_can_split_regions_without_changing_hardware(self):
        prices=[{'region':'cheap','estimated_hour_usd':1,'instance_type':'m7g.4xlarge'},{'region':'next','estimated_hour_usd':2,'instance_type':'m7g.4xlarge'}]
        capacity={'cheap':{'slots':1,'zone':'cheap-a'},'next':{'slots':3,'zone':'next-a'}}
        rows=select(['bifrost','busbar'],prices,capacity,'cheapest')
        self.assertEqual([r['region'] for r in rows],['cheap','next'])
        self.assertEqual({r['instance_type'] for r in rows},{'m7g.4xlarge'})
        self.assertEqual({r['region'] for r in select(['bifrost','busbar'],prices,capacity,'same-region')},{'next'})
    def test_full_vpc_region_is_skipped_before_placement(self):
        sdk=Mock();ec2=Mock();quotas=Mock()
        sdk.client.side_effect=lambda service,**kwargs:ec2 if service=='ec2' else quotas
        quotas.get_service_quota.return_value={'Quota':{'Value':5}}
        ec2.describe_vpcs.return_value={'Vpcs':[{}]*5}
        self.assertEqual(capacity(sdk,'cheap','m7g.4xlarge')['slots'],0)
        ec2.describe_instance_type_offerings.assert_not_called()
        rows=select(['rust'],[{'region':'cheap'},{'region':'next'}],{'cheap':{'slots':0},'next':{'slots':1,'zone':'next-a'}},'cheapest')
        self.assertEqual(rows[0]['region'],'next')
    def region_sdk(self,vpcs,running=()):
        sdk=Mock();ec2=Mock();quotas=Mock()
        sdk.client.side_effect=lambda service,**kwargs:ec2 if service=='ec2' else quotas
        quotas.get_service_quota.side_effect=lambda ServiceCode,QuotaCode:{'Quota':{'Value':5 if ServiceCode=='vpc' else 256}}
        ec2.describe_vpcs.return_value={'Vpcs':[{}]*vpcs}
        ec2.describe_instance_type_offerings.return_value={'InstanceTypeOfferings':[{'Location':'r-a'}]}
        ec2.describe_instances.return_value={'Reservations':[{'Instances':[{'InstanceType':t} for t in running]}]}
        cores={'m7g.4xlarge':16,'p4d.24xlarge':96}
        ec2.describe_instance_types.side_effect=lambda InstanceTypes:{'InstanceTypes':[{'InstanceType':t,'VCpuInfo':{'DefaultVCpus':cores[t]}} for t in InstanceTypes]}
        return sdk
    def test_vpc_quota_only_matters_while_a_vpc_is_still_to_be_created(self):
        self.assertEqual(capacity(self.region_sdk(5),'r','m7g.4xlarge')['reason'],'regional VPC quota exhausted')
        self.assertEqual(capacity(self.region_sdk(5),'r','m7g.4xlarge',needs_vpc=False),{'slots':16,'zone':'r-a','quota_vcpus':256})
    def test_only_standard_families_use_the_standard_quota(self):
        self.assertEqual(capacity(self.region_sdk(1,['p4d.24xlarge','m7g.4xlarge']),'r','m7g.4xlarge')['slots'],15)
    def test_priced_disk_is_the_disk_the_launcher_attaches(self):
        script=(Path(__file__).resolve().parents[1]/'run-on-ec2.sh').read_text()
        attached={int(size) for size in re.findall(r'"VolumeSize":(\d+)',script)}
        self.assertEqual(attached,{inspect.signature(live_prices).parameters['disk_gb'].default})
    def test_insufficient_quota_never_silently_changes_instance_type(self):
        with self.assertRaises(ValueError):select(['a'],[{'region':'cheap'}],{'cheap':{'slots':0}},'cheapest')
    def test_cleanup_refuses_someone_elses_vpc(self):
        client=Mock();client.describe_vpcs.return_value={'Vpcs':[{'Tags':[{'Key':'purpose','Value':'modernci'}]}]}
        with self.assertRaises(ValueError):cleanup(client,{'vpc_id':'vpc-other','run_id':'mine'},Path('/unused'))
        client.delete_vpc.assert_not_called()
    def test_cleanup_waits_for_instance_harvest(self):
        client=Mock();client.describe_vpcs.return_value={'Vpcs':[{'Tags':[{'Key':'purpose','Value':'gateway-bench'},{'Key':'run','Value':'mine'}]}]}
        client.describe_instances.return_value={'Reservations':[{'Instances':[{'InstanceId':'i-live'}]}]}
        with self.assertRaises(RuntimeError):cleanup(client,{'vpc_id':'vpc-owned','run_id':'mine'},Path('/unused'))
        client.delete_vpc.assert_not_called()
    def test_a_retained_network_is_removed_from_its_journal(self):
        sdk=Mock();client=sdk.client.return_value
        client.describe_vpcs.return_value={'Vpcs':[{'Tags':bench_network.tags('mine')}]}
        client.describe_instances.return_value={'Reservations':[]}
        with tempfile.TemporaryDirectory() as tmp:
            journal=Path(tmp)/'network-r.json'
            journal.write_text(json.dumps({'run_id':'mine','region':'r','vpc_id':'vpc-1'}))
            with patch.object(aws_sdk,'session',return_value=sdk) as session,patch.object(aws_sdk,'verify_account') as verify:
                bench_network.main(str(journal))
            self.assertTrue(json.loads(journal.read_text())['deleted'])
        session.assert_called_once_with('r');verify.assert_called_once_with(sdk)
        client.delete_vpc.assert_called_once_with(VpcId='vpc-1')
    def test_interrupted_create_deletes_the_half_built_network(self):
        client=Mock();client.meta.region_name='r'
        client.create_vpc.return_value={'Vpc':{'VpcId':'vpc-1'}}
        client.get_waiter.return_value.wait.side_effect=KeyboardInterrupt
        client.describe_vpcs.return_value={'Vpcs':[{'Tags':[{'Key':'purpose','Value':'gateway-bench'},{'Key':'run','Value':'mine'}]}]}
        client.describe_instances.return_value={'Reservations':[]}
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(KeyboardInterrupt):create(client,'mine','r-a',Path(tmp)/'network.json')
        client.delete_vpc.assert_called_once_with(VpcId='vpc-1')
    def test_account_selection_is_explicit_and_verified(self):
        with patch.dict(os.environ,{},clear=True):
            with self.assertRaises(ValueError):expected_account()
        client=Mock();client.client.return_value.get_caller_identity.return_value={'Account':'999999999999'}
        with patch.dict(os.environ,{'OTB_AWS_ACCOUNT_ID':'123456789012'}):
            with self.assertRaises(ValueError):verify_account(client)
    def test_an_instance_listing_from_another_account_is_refused(self):
        sdk=Mock();client=sdk.client.return_value
        client.get_caller_identity.return_value={'Account':'999999999999'}
        client.describe_instances.return_value={'Reservations':[]}
        with patch.dict(os.environ,{'OTB_AWS_ACCOUNT_ID':'123456789012'}),patch.dict(sys.modules,{'jmespath':Mock()}),patch.object(aws_sdk,'session',return_value=sdk):
            with self.assertRaisesRegex(ValueError,'account mismatch'):aws_sdk.main(['ec2','describe-instances','--output','json'])
        self.assertEqual(client.get_caller_identity.call_count,1)
        client.describe_instances.assert_not_called()

if __name__=='__main__':unittest.main()
