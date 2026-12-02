#!/bin/sh
# Runs the control plane on the system VM; tools/ts/deploy.ts runs it over SSH:
#   control-plane.sh <image> <admin-token> <secret-key> <system-ip> <cluster>...
# The Hub, the Managers, Postgres and Pebble share the VM's network (host networking), with the
# node binary mounted over the image's so a new binary only needs a restart. Postgres backs the
# Hub and cluster c1 (the others use the memory store). Pebble is the ACME server of the ingress
# certificates; it skips validation, so test host names need no DNS. Ingress nodes reach it as
# "pebble", a name in its certificate (the join adds it to /etc/hosts). The Hub listens on 7440,
# the Manager of the i-th cluster on 7441 + i. Prints the Hub's CA hash.
set -eu
image=$1 admin=$2 secret_key=$3 system_ip=$4
shift 4
run() { name=$1; shift; sudo docker run -d --name atl-$name --network host --restart unless-stopped \
  -v /usr/local/bin/atellar:/usr/local/bin/atellar:ro "$@" >/dev/null; }
for c in $(sudo docker ps -aq --filter name=atl-); do sudo docker rm -f $c >/dev/null; done
sudo mkdir -p /etc/atellar
run postgres -e POSTGRES_PASSWORD=atellar -e POSTGRES_DB=hub postgres:16-alpine
until sudo docker exec atl-postgres psql -qU postgres -h 127.0.0.1 -c 'create database c1' 2>/dev/null; do sleep 1; done
run pebble -e PEBBLE_VA_ALWAYS_VALID=1 -e PEBBLE_VA_NOSLEEP=1 ghcr.io/letsencrypt/pebble:latest
until sudo docker cp atl-pebble:/test/certs/pebble.minica.pem /etc/atellar/pebble.pem 2>/dev/null; do sleep 1; done
pg=postgres://postgres:atellar@127.0.0.1:5432
run hub -v /etc/atellar/pebble.pem:/etc/atellar/pebble.pem:ro $image hub run \
  --database-url "$pg/hub?sslmode=disable" --admin-token $admin --secret-key $secret_key \
  --system-image docker.io/library/$image --acme-directory https://pebble:14000/dir --acme-ca /etc/atellar/pebble.pem
until hash=$(sudo docker logs atl-hub 2>&1 | grep -om1 'ca=sha256:[0-9a-f]*'); do sleep 1; done
hash=${hash#ca=}
cli() { sudo env ATELLAR_CONFIG=/etc/atellar/cli.json atellar "$@"; }
until cli login --hub 127.0.0.1:7440 --token $admin --ca-cert-hash $hash --name local >/dev/null 2>&1; do sleep 1; done
port=7441
for cluster; do
  cli clusters create $cluster --label name=$cluster >/dev/null
  token=$(cli join-tokens create --kind manager --cluster $cluster | sed -n 's/.*--token \([^ ]*\).*/\1/p')
  db=
  [ $cluster = c1 ] && db=" --database-url '$pg/c1?sslmode=disable'"
  run manager-$cluster --entrypoint sh $image -c "atellar manager join --hub 127.0.0.1:7440 --token $token --ca-cert-hash $hash \
    && exec atellar manager run --listen :$port --advertise $system_ip:$port$db"
  port=$((port + 1))
done
echo $hash
