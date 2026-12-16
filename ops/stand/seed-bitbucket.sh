#!/usr/bin/env bash
# Bitbucket Data Center seed: STUB until the user supplies an evaluation license.
#
# 1. Get a Bitbucket Data Center evaluation license (my.atlassian.com, Server ID
#    shown on the setup wizard at http://localhost:7990 through tunnel.sh).
# 2. Either finish the wizard by hand (DB is preconfigured by compose), or write
#    bitbucket.env in the stand directory (chmod 600, gitignored) and recreate the container:
#      SETUP_DISPLAYNAME=lanternfish stand
#      SETUP_LICENSE=<license>
#      SETUP_SYSADMIN_USERNAME=stadmin
#      SETUP_SYSADMIN_PASSWORD=<random; also add BITBUCKET_ADMIN_PASSWORD to secrets.env>
#      SETUP_SYSADMIN_DISPLAYNAME=Stand Admin
#      SETUP_SYSADMIN_EMAILADDRESS=stadmin@example.test
#    then: docker compose -p lf-stand --profile bitbucket up -d --force-recreate bitbucket
# 3. Implement the TODOs below and run this script.
#
# Planned mapping (same matrix as expected.tsv):
#   users    POST /rest/api/latest/admin/users?name=&password=&displayName=&emailAddress=
#   groups   POST /rest/api/latest/admin/groups?name=; POST /rest/api/latest/admin/groups/add-users
#   project  ACME (private): POST /rest/api/latest/projects
#   repos    POST /rest/api/latest/projects/ACME/repos; push over http://stadmin@127.0.0.1:7990/scm/acme/<r>.git
#   reads    PUT /rest/api/latest/projects/ACME/repos/<r>/permissions/groups?permission=REPO_READ&name=<g>
#            PUT .../permissions/users?permission=REPO_READ&name=dave (ops-secrets)
#   internal handbook/monorepo: PUT /rest/api/latest/projects/ACME/permissions/PROJECT_READ/all?allow=true
#            is project-wide, so put them in a second project ACMEINT with that default
#   public   oss-tool: POST /rest/api/latest/projects/ACME/repos/oss-tool {"public":true}
#            (needs feature.public.access, on by default)
set -euo pipefail
. "$(dirname "$0")/lib.sh"
load_secrets
[ -n "${BITBUCKET_ADMIN_PASSWORD:-}" ] || die "Bitbucket needs the user's evaluation license first; see the header of $0"
# TODO(P7): implement the mapping above once a license is installed.
die "seed-bitbucket.sh is a stub; see the header"
