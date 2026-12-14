cd "$(dirname "$0")"
H=${HAMSTER:-./hamster-wheel}
q() { for i in 1 2 3 4 5 6; do curl -s --noproxy '*' -H 'Host: localhost' http://127.0.0.1:18080/; done | sort | uniq -c; }
m() { curl -s --noproxy '*' http://127.0.0.1:19090/metrics | grep -E 'hamster_proxy_(upstream_unhealthy|health_check_failures_total)\{'; }
echo '$ hamster-wheel --config hc.toml --validate | grep proxy'
$H --config hc.toml --validate | grep proxy_upstream
python3 uph.py 18101 A & PA=$!; python3 uph.py 18102 B & PB=$!
$H --config hc.toml > hc.log 2>&1 & PH=$!
sleep 1.5
echo; echo '$ 6 yeu cau, ca hai khoe'; q
echo; echo '$ B: trang /health tra 503 (app van chay), cho 3 s'
touch B.down; sleep 3.2; m; echo '$ 6 yeu cau'; q
echo; echo '$ B: /health tra 200 lai, cho 3 s'
rm -f B.down; sleep 3.2; m; echo '$ 6 yeu cau'; q
echo; echo '$ log cua Hamster'; cat hc.log
kill $PH $PA $PB; wait 2>/dev/null
