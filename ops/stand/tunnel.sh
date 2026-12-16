#!/usr/bin/env bash
# Prints the SSH tunnel to run on the dev machine. The stand binds only to 127.0.0.1 on the host.
HOST="${1:?usage: tunnel.sh <ssh-host>}"
cat <<CMD
ssh -N -o ExitOnForwardFailure=yes \\
  -L 3000:127.0.0.1:3000   -L 2222:127.0.0.1:2222 \\
  -L 8929:127.0.0.1:8929   -L 2224:127.0.0.1:2224 \\
  -L 18080:127.0.0.1:8080  -L 29418:127.0.0.1:29418 \\
  -L 7990:127.0.0.1:7990   -L 7999:127.0.0.1:7999 \\
  $HOST
# Gitea     http://localhost:3000   GitLab http://localhost:8929
# Gerrit    http://localhost:18080  Bitbucket http://localhost:7990
CMD
