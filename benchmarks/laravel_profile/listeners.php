<?php
$appPath = $argv[1]; $path = $argv[2] ?? '/login'; $n = (int)($argv[3] ?? 2000);
require $appPath . '/vendor/autoload.php';
use Laravel\Octane\{ApplicationFactory, RequestContext, Worker, OctaneResponse, CurrentApplication};
use Laravel\Octane\Contracts\Client;
use Laravel\Octane\Events\{RequestReceived, RequestTerminated};
use Illuminate\Http\Request;
use Illuminate\Contracts\Http\Kernel;
final class NullClient implements Client {
    public function marshalRequest(RequestContext $context): array { return [$context->request, $context]; }
    public function respond(RequestContext $context, OctaneResponse $response): void {}
    public function error(Throwable $e, \Illuminate\Foundation\Application $app, Request $request, RequestContext $context): void { fwrite(STDERR, $e->getMessage()."\n"); }
}
$worker = new Worker(new ApplicationFactory($appPath), new NullClient());
$worker->boot();
$app = $worker->application();
$make = fn () => Request::create($path, 'GET', [], [], [], ['HTTP_HOST' => 'localhost', 'REMOTE_ADDR' => '127.0.0.1']);
$listeners = $app['config']['octane.listeners'][RequestReceived::class] ?? [];
$expanded = [];
foreach ($listeners as $l) { if (is_array($l)) { foreach ($l as $x) $expanded[] = $x; } else $expanded[] = $l; }
$acc = []; $kernel = 0;
for ($round = 0; $round < 2; $round++) {
  $acc = []; $kernel = 0; $count = $round ? $n : 300;
  for ($i = 0; $i < $count; $i++) {
    $request = $make();
    CurrentApplication::set($sandbox = clone $app);
    $event = new RequestReceived($app, $sandbox, $request);
    foreach ($expanded as $class) {
        $t = hrtime(true);
        (new $class)->handle($event);
        $acc[$class] = ($acc[$class] ?? 0) + hrtime(true) - $t;
    }
    $t = hrtime(true);
    $response = $sandbox->make(Kernel::class)->handle($request);
    $sandbox->make(Kernel::class)->terminate($request, $response);
    $kernel += hrtime(true) - $t;
    $sandbox['events']->dispatch(new RequestTerminated($app, $sandbox, $request, $response));
    $sandbox->flush();
    $app->make('view.engine.resolver')->forget('blade'); $app->make('view.engine.resolver')->forget('php');
    CurrentApplication::set($app); unset($sandbox);
  }
}
arsort($acc);
foreach ($acc as $k => $v) printf("%6.1f us %s\n", $v / $n / 1000, substr($k, strrpos($k, '\\') + 1));
printf("%6.1f us listeners total (%d)\n", array_sum($acc) / $n / 1000, count($expanded));
printf("%6.1f us kernel handle+terminate\n", $kernel / $n / 1000);
$other = $app['events']->getListeners(RequestReceived::class);
printf("event dispatcher has %d listeners for RequestReceived\n", count($other));
