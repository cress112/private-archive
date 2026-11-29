#!/bin/bash
# Shared launch boundary for CLI, GUI, and the macOS bundle.
# The SDK resolves and refreshes credentials for the selected profile.
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
    return 0
fi
set +x
set +v

if [[ $# -lt 1 ]]; then
    printf '%s\n' 'private-archive: session launcher requires an executable' >&2
    exit 2
fi
archive_binary=$1
shift
archive_profile=${PRIVATE_ARCHIVE_AWS_PROFILE:-${AWS_PROFILE:-private-archive}}
PATH="${PATH:-/usr/bin:/bin}:/usr/local/bin:/opt/homebrew/bin"
export PATH

unset AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY SECRET_ACCESS_KEY AWS_SESSION_TOKEN AWS_SECURITY_TOKEN \
    AWS_CREDENTIAL_EXPIRATION AWS_ROLE_ARN AWS_ROLE_SESSION_NAME AWS_WEB_IDENTITY_TOKEN_FILE \
    AWS_CONTAINER_CREDENTIALS_RELATIVE_URI AWS_CONTAINER_CREDENTIALS_FULL_URI \
    AWS_CONTAINER_AUTHORIZATION_TOKEN AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE \
    AWS_ACCOUNT_ID AWS_DEFAULT_PROFILE AWS_ENDPOINT_URL AWS_ENDPOINT_URL_S3 AWS_ENDPOINT_URL_STS
export AWS_PROFILE="$archive_profile" AWS_EC2_METADATA_DISABLED=true

archive_region=${AWS_REGION:-${AWS_DEFAULT_REGION:-}}
if [[ -n "$archive_region" ]]; then
    export AWS_REGION="$archive_region" AWS_DEFAULT_REGION="$archive_region"
else
    unset AWS_REGION AWS_DEFAULT_REGION
fi
unset PRIVATE_ARCHIVE_AWS_PROFILE
exec "$archive_binary" "$@"
