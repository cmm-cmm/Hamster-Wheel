<?php
$appPath = $argv[1]; $path = $argv[2] ?? '/login'; $n = (int)($argv[3] ?? 2000);
require $appPath . '/vendor/autoload.php';
$app = require $appPath . '/bootstrap/app.php';
$kernel = $app->make(Illuminate\Contracts\Http\Kernel::class);
$make = fn () => Illuminate\Http\Request::create($path, 'GET', [], [], [], ['HTTP_HOST' => 'localhost', 'REMOTE_ADDR' => '127.0.0.1']);
for ($i = 0; $i < 300; $i++) { $r = $make(); $resp = $kernel->handle($r); $kernel->terminate($r, $resp); }
$t = hrtime(true);
for ($i = 0; $i < $n; $i++) { $r = $make(); $resp = $kernel->handle($r); $kernel->terminate($r, $resp); }
printf("path=%s bare_kernel_no_isolation=%.0f us status=%d\n", $path, (hrtime(true) - $t) / $n / 1000, $resp->getStatusCode());
