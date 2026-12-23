<?php
// Includes $argv[1], says what it got, then lives until a line arrives on stdin.
$value = include $argv[1];
$s = opcache_get_status(false);
echo $value, ' start=', $s['opcache_statistics']['start_time'] ?? '-', ' scripts=', $s['opcache_statistics']['num_cached_scripts'] ?? '-', ' jit=', (int) ($s['jit']['on'] ?? 0), "\n";
flush();
fgets(STDIN);
