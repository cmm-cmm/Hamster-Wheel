<?php

declare(strict_types=1);

/**
 * Lists what of an application's Laravel and Octane differs from the code
 * laravel_cycle.php was compared with (laravel_cycle_reviewed.php).
 *
 *   php laravel_cycle_check.php /path/to/app
 *
 * Exits with 1 when anything differs: that application is then served by
 * Octane's own Worker::handle(). For each method it prints the digest to add
 * once the method's change has been read and laravel_cycle.php agrees with it.
 */

$appPath = $argv[1] ?? '';
if ($appPath === '' || ! is_file("{$appPath}/vendor/autoload.php")) {
    fwrite(STDERR, "usage: php laravel_cycle_check.php /path/to/app\n");
    exit(2);
}
require "{$appPath}/vendor/autoload.php";
if (! class_exists(Laravel\Octane\Worker::class)) {
    fwrite(STDERR, "{$appPath} does not require laravel/octane\n");
    exit(2);
}
require __DIR__ . '/laravel_cycle.php';

$different = 0;
foreach (HAMSTER_CYCLE_REVIEWED as $method => $digests) {
    [$class, $name] = explode('::', $method);
    $digest = hamster_method_digest($class, $name);
    if (! in_array($digest, $digests, true)) {
        $different++;
        fwrite(STDOUT, "{$method} " . ($digest ?? 'is missing') . "\n");
    }
}
$defaults = [
    ...Laravel\Octane\Octane::prepareApplicationForNextOperation(),
    ...Laravel\Octane\Octane::prepareApplicationForNextRequest(),
];
foreach (array_diff($defaults, HAMSTER_CYCLE_LISTENERS) as $listener) {
    $different++;
    fwrite(STDOUT, "{$listener} is a new default listener\n");
}
foreach (array_diff(HAMSTER_CYCLE_LISTENERS, $defaults) as $listener) {
    $different++;
    fwrite(STDOUT, "{$listener} is no longer a default listener\n");
}
if ($different === 0 && $defaults !== HAMSTER_CYCLE_LISTENERS) {
    $different++;
    fwrite(STDOUT, "the default listeners are in another order\n");
}
fwrite(STDOUT, 'Laravel ' . Illuminate\Foundation\Application::VERSION . ': '
    . ($different === 0 ? "served by HamsterOctaneCycle\n" : "{$different} differences, served by Octane's own cycle\n"));
exit($different === 0 ? 0 : 1);
