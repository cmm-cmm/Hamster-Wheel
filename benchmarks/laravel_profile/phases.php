<?php
$appPath = $argv[1]; $path = $argv[2] ?? '/login'; $n = (int)($argv[3] ?? 2000);
require $appPath . '/vendor/autoload.php';
use Laravel\Octane\{ApplicationFactory, RequestContext, Worker, OctaneResponse, CurrentApplication, ApplicationGateway};
use Laravel\Octane\Contracts\Client;
use Laravel\Octane\Events\{RequestReceived, RequestHandled, RequestTerminated};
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
$boot = (fn () => $this->bootRequest ?? null)->call($worker);
$make = fn () => Request::create($path, 'GET', [], [], [], ['HTTP_HOST' => 'localhost', 'REMOTE_ADDR' => '127.0.0.1']);
$names = ['clone','received','kernel','handled','terminate_kernel','terminated','flush','forget_engines','reset'];
$acc = array_fill_keys($names, 0);
$events = $app['events'];
for ($round = 0; $round < 2; $round++) {
  $acc = array_fill_keys($names, 0); $count = $round ? $n : 300;
  for ($i = 0; $i < $count; $i++) {
    $request = $make(); $request->enableHttpMethodParameterOverride();
    $t = hrtime(true);
    CurrentApplication::set($sandbox = clone $app);
    $t1 = hrtime(true); $acc['clone'] += $t1 - $t;
    $sandbox['events']->dispatch(new RequestReceived($app, $sandbox, $request));
    $t2 = hrtime(true); $acc['received'] += $t2 - $t1;
    $response = $sandbox->make(Kernel::class)->handle($request);
    $t3 = hrtime(true); $acc['kernel'] += $t3 - $t2;
    $sandbox['events']->dispatch(new RequestHandled($sandbox, $request, $response));
    $t4 = hrtime(true); $acc['handled'] += $t4 - $t3;
    $sandbox->make(Kernel::class)->terminate($request, $response);
    $t5 = hrtime(true); $acc['terminate_kernel'] += $t5 - $t4;
    $sandbox['events']->dispatch(new RequestTerminated($app, $sandbox, $request, $response));
    $route = $request->route(); if ($route && method_exists($route, 'flushController')) $route->flushController();
    $t6 = hrtime(true); $acc['terminated'] += $t6 - $t5;
    $sandbox->flush();
    $t7 = hrtime(true); $acc['flush'] += $t7 - $t6;
    $app->make('view.engine.resolver')->forget('blade');
    $app->make('view.engine.resolver')->forget('php');
    $t8 = hrtime(true); $acc['forget_engines'] += $t8 - $t7;
    $app->instance('request', $boot);
    (fn () => $this->currentRequest = null)->call($app->make('router'));
    if ($app->resolved('auth')) { $app->make('auth')->forgetGuards(); }
    $status = $response->getStatusCode(); unset($sandbox, $request, $response);
    CurrentApplication::set($app);
    $acc['reset'] += hrtime(true) - $t8;
  }
}
$total = array_sum($acc);
foreach ($acc as $k => $v) printf("%-17s %6.0f us\n", $k, $v / $n / 1000);
printf("%-17s %6.0f us  (status %d)\n", 'total', $total / $n / 1000, $status);
