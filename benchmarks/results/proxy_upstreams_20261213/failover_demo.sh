set -u
cd $(dirname "$0")
python3 up.py 18101 A & PA=$!
python3 up.py 18102 B & PB=$!
${HAMSTER:-./hamster-wheel} --config lb.toml > hamster.log 2>&1 & PH=$!
sleep 1
echo "$ for i in 1..6: curl localhost:18080/   (ca hai upstream song)"
for i in 1 2 3 4 5 6; do curl -s --noproxy '*' -H 'Host: localhost' http://127.0.0.1:18080/; done | sort | uniq -c
echo
echo "$ oha -z 12s -c 16 ... ; giay thu 4 tat upstream B (kill)"
${OHA:-oha} -z 12s -c 16 --no-tui -H 'Host: localhost' http://127.0.0.1:18080/ > oha.txt 2>&1 & PO=$!
sleep 4; kill $PB; echo "[t=4s] da tat upstream B (pid $PB)"
wait $PO
sed -n '/Summary/,/Requests\/sec/p' oha.txt
sed -n '/Status code distribution/,/^$/p' oha.txt
grep -i -A3 "Error distribution" oha.txt || echo "Error distribution: (khong co loi)"
echo
echo "$ curl admin /metrics | grep failover|down|connect_failures"
curl -s --noproxy '*' http://127.0.0.1:19090/metrics | grep -E 'hamster_proxy_(failovers_total|upstream_down|connect_failures_total)\{'
echo
echo "$ bat lai B, cho fail_timeout=10s, gui 6 yeu cau"
python3 up.py 18102 B & PB=$!
sleep 11
for i in 1 2 3 4 5 6; do curl -s --noproxy '*' -H 'Host: localhost' http://127.0.0.1:18080/; done | sort | uniq -c
curl -s --noproxy '*' http://127.0.0.1:19090/metrics | grep -E 'hamster_proxy_upstream_down\{'
echo
echo "$ log cua Hamster"
cat hamster.log
kill $PA $PB $PH 2>/dev/null; wait 2>/dev/null
