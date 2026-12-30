#!/usr/bin/env bash
set -euo pipefail
bucket=paradedb-benchmark-segments
export AWS_REGION=us-east-1
aws s3api get-bucket-versioning --bucket "$bucket" | jq -se '.[0].Status=="Enabled"'
aws s3api get-public-access-block --bucket "$bucket" | jq -se '
  .[0].PublicAccessBlockConfiguration | .BlockPublicAcls and .IgnorePublicAcls and .BlockPublicPolicy and .RestrictPublicBuckets'
aws s3api get-bucket-encryption --bucket "$bucket" | jq -se '
  .[0].ServerSideEncryptionConfiguration.Rules | any(.ApplyServerSideEncryptionByDefault != null)'
