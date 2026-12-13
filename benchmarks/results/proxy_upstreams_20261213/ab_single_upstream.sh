cd $(dirname "$0")
./hw-new --config origin.toml > origin.log 2>&1 & PO=$!
sleep 0.5
for bin in new dev dev new new dev dev new new dev dev new; do
  ./hw-$bin --config single.toml > p.log 2>&1 & PP=$!
  sleep 0.5
  ${OHA:-oha} -z 8s -c 32 --no-tui -H 'Host: localhost' http://127.0.0.1:18080/index.txt > o.txt 2>&1
  rps=$(grep -m1 'Requests/sec' o.txt | awk '{print $2}'); ok=$(grep -m1 'Success rate' o.txt | awk '{print $3}')
  echo "$bin rps=$rps success=$ok"
  kill $PP; wait $PP 2>/dev/null
done
kill $PO; wait 2>/dev/null
