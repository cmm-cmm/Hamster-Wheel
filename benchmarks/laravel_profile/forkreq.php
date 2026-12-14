<?php
// Process isolation instead of Octane's sandbox: a booted, warmed parent
// forks one child per request; the child serves it on the base application
// and exits. Measures wall and CPU (parent + children) per request.
$appPath = $argv[1]; $path = $argv[2] ?? '/login'; $n = (int)($argv[3] ?? 1000);
require $appPath . '/vendor/autoload.php';
$app = require $appPath . '/bootstrap/app.php';
$kernel = $app->make(Illuminate\Contracts\Http\Kernel::class);
$make = fn () => Illuminate\Http\Request::create($path, 'GET', [], [], [], ['HTTP_HOST' => 'localhost', 'REMOTE_ADDR' => '127.0.0.1']);
for ($i = 0; $i < 50; $i++) { $r = $make(); $resp = $kernel->handle($r); $kernel->terminate($r, $resp); }
gc_collect_cycles();
$sock = stream_socket_pair(STREAM_PF_UNIX, STREAM_SOCK_STREAM, 0);
$ru0 = getrusage(); $ruc0 = getrusage(1); $t = hrtime(true); $bytes = 0;
for ($i = 0; $i < $n; $i++) {
    $pid = pcntl_fork();
    if ($pid === 0) {
        $r = $make(); $resp = $kernel->handle($r);
        $body = $resp->getContent();
        fwrite($sock[1], pack('N', strlen($body)) . $body);
        $kernel->terminate($r, $resp);
        posix_kill(getmypid(), SIGKILL);
    }
    $len = unpack('N', fread($sock[0], 4))[1]; $got = 0;
    while ($got < $len) { $got += strlen(fread($sock[0], $len - $got)); }
    $bytes += $got;
    pcntl_waitpid($pid, $status);
}
$wall = (hrtime(true) - $t) / $n / 1000;
$ru = getrusage(); $ruc = getrusage(1);
$cpu = fn ($a, $b) => ($b['ru_utime.tv_sec'] - $a['ru_utime.tv_sec']) * 1e6 + ($b['ru_utime.tv_usec'] - $a['ru_utime.tv_usec']) + ($b['ru_stime.tv_sec'] - $a['ru_stime.tv_sec']) * 1e6 + ($b['ru_stime.tv_usec'] - $a['ru_stime.tv_usec']);
printf("path=%s fork-per-request wall=%.0f us cpu parent=%.0f children=%.0f us/request bytes=%d rss=%d MiB\n", $path, $wall, $cpu($ru0, $ru) / $n, $cpu($ruc0, $ruc) / $n, $bytes / $n, memory_get_usage(true) >> 20);
