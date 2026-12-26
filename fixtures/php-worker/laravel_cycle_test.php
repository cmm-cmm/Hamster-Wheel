<?php

declare(strict_types=1);

/**
 * Compares HamsterOctaneCycle with the Laravel\Octane\Worker::handle() it
 * stands in for.
 *
 * Set HAMSTER_LARAVEL_TEST_PATH to an application with laravel/octane. For
 * each scenario the script runs itself three times, once with Octane's own
 * handle(), once with the cycle's and once with prepareNext() before it, each
 * in a process of its own, sends the same requests and records everything a request can see:
 * what is left of the state the request before it dirtied on purpose, which
 * application and request each service holds, the order of events, middleware
 * and callbacks, responses, and what the worker holds between requests. The
 * three records must be the same.
 */

use Illuminate\Contracts\Http\Kernel as KernelContract;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Route as Routes;
use Laravel\Octane\Events;
use Laravel\Octane\RequestContext;

const HAMSTER_CYCLE_SCENARIOS = [
    'plain', 'listeners', 'wildcard', 'late-listener', 'fake-events', 'container-hooks', 'octane-route',
    'duration', 'kernel-subclass', 'https', 'failing-terminate', 'failing-listener', 'unwarmed',
    'cached-routes',
];

$appPath = getenv('HAMSTER_LARAVEL_TEST_PATH');
if (! is_string($appPath) || $appPath === '') {
    throw new RuntimeException('HAMSTER_LARAVEL_TEST_PATH is required');
}
$scenario = $argv[1] ?? null;
$mode = $argv[2] ?? null;

if ($scenario === null) {
    $failures = 0;
    foreach (HAMSTER_CYCLE_SCENARIOS as $name) {
        $records = [];
        foreach (['octane', 'cycle', 'ahead'] as $way) {
            $command = [PHP_BINARY, __FILE__, $name, $way];
            // A file, not a second pipe: a full pipe nobody reads would stop
            // the run half way.
            $log = (string) tempnam(sys_get_temp_dir(), 'hamster-cycle-');
            $process = proc_open($command, [1 => ['pipe', 'w'], 2 => ['file', $log, 'w']], $pipes);
            $output = stream_get_contents($pipes[1]);
            $status = proc_close($process);
            $errors = file_get_contents($log);
            unlink($log);
            if ($status !== 0 || ! str_contains((string) $output, "\nend\n")) {
                fwrite(STDERR, "FAIL {$name}: the {$way} run failed\n" . substr((string) $errors, 0, 4000) . "\n");
                exit(1);
            }
            $records[$way] = explode("\n", (string) $output);
        }
        foreach (['cycle', 'ahead'] as $way) {
            foreach ($records['octane'] as $index => $line) {
                if ($line !== ($records[$way][$index] ?? null)) {
                    $failures++;
                    fwrite(STDERR, "FAIL {$name}, line {$index}\n  octane: {$line}\n  {$way}:  "
                        . ($records[$way][$index] ?? 'nothing') . "\n");
                }
            }
            if (count($records['octane']) !== count($records[$way])) {
                $failures++;
                fwrite(STDERR, "FAIL {$name}: the records differ in length\n");
            }
        }
        fwrite(STDOUT, "{$name}: " . count($records['octane']) . " lines compared\n");
    }
    if ($failures !== 0) {
        exit(1);
    }
    fwrite(STDOUT, count(HAMSTER_CYCLE_SCENARIOS) . " scenarios are the same all three ways\n");
    exit(0);
}

require rtrim($appPath, "/\\") . '/vendor/autoload.php';
require __DIR__ . '/laravel_lifecycle.php';
require __DIR__ . '/laravel_cycle.php';

/** One line of the record. */
function hamster_note(string $what, mixed $value = null): void
{
    $line = json_encode([$what, $value], JSON_UNESCAPED_SLASHES | JSON_PARTIAL_OUTPUT_ON_ERROR);
    // Session IDs, tokens and paths of this run are not part of the comparison.
    fwrite(STDOUT, preg_replace('/"[A-Za-z0-9]{40}"/', '"random"', (string) $line) . "\n");
}

/** A property of any object, however it is declared. */
function hamster_peek(object $object, string $property): mixed
{
    for ($class = new ReflectionClass($object); $class !== false; $class = $class->getParentClass()) {
        if ($class->hasProperty($property)) {
            $reflection = $class->getProperty($property);

            return $reflection->isInitialized($object) ? $reflection->getValue($object) : 'uninitialized';
        }
    }

    return 'no such property';
}

final class HamsterCycleClient implements Laravel\Octane\Contracts\Client, Laravel\Octane\Contracts\StoppableClient
{
    public function marshalRequest(RequestContext $context): array
    {
        return [$context->request, $context];
    }

    public function respond(RequestContext $context, Laravel\Octane\OctaneResponse $response): void
    {
        $sent = $response->response;
        hamster_note('response', [$sent->getStatusCode(), $response->outputBuffer,
            $sent->getStatusCode() < 400 ? $sent->getContent() : get_class($sent)]);
        $names = array_keys($sent->headers->all());
        hamster_note('headers', array_values(array_diff($names, ['date'])));
        hamster_note('cookies', array_map(static fn ($cookie) => $cookie->getName(), $sent->headers->getCookies()));
    }

    public function error(
        Throwable $error,
        Illuminate\Foundation\Application $app,
        Request $request,
        RequestContext $context
    ): void {
        hamster_note('client error', [get_class($error), $error->getMessage(), $request->path()]);
    }

    public function stop(): void
    {
        hamster_note('client stopped');
    }
}

final class HamsterCycleEndless
{
    public static int $built = 0;

    public function __construct()
    {
        self::$built++;
    }

    public function handle(Request $request, Closure $next, string ...$parameters): mixed
    {
        hamster_note('endless middleware', $parameters);

        return $next($request);
    }
}

final class HamsterCycleTerminable
{
    public function handle(Request $request, Closure $next, string ...$parameters): mixed
    {
        return $next($request);
    }

    public function terminate(Request $request, object $response): void
    {
        hamster_note('terminable middleware ends', [$request->path(), $response->getStatusCode(), app('request')->path()]);
    }
}

/** Bound in the container to something that does have terminate(). */
final class HamsterCycleBound
{
    public function handle(Request $request, Closure $next): mixed
    {
        return $next($request);
    }
}

/** Stands for each optional package Octane prepares, and notes that it did. */
final class HamsterCyclePackage
{
    public function __construct(private string $name) {}

    public function __call(string $method, array $arguments): void
    {
        hamster_note($this->name, [$method, array_map(static fn ($value) => $value === app(), $arguments)]);
    }

    // The listeners look for these with method_exists().
    public function flushShared(): void { $this->__call(__FUNCTION__, []); }
    public function flushState(): void { $this->__call(__FUNCTION__, []); }
    public function forgetEngines(): void { $this->__call(__FUNCTION__, []); }
    public function forgetDrivers(): void { $this->__call(__FUNCTION__, []); }
}

/** A log processor that has state of its own to forget. */
final class HamsterCycleProcessor implements Monolog\Processor\ProcessorInterface, Monolog\ResettableInterface
{
    public function __invoke(Monolog\LogRecord $record): Monolog\LogRecord
    {
        return $record;
    }

    public function reset(): void
    {
        hamster_note('log processor reset');
    }
}

final class HamsterCycleController
{
    private int $calls = 0;

    public function __invoke(): string
    {
        return 'call ' . ++$this->calls;
    }
}

/** What the current request finds before it touches anything. */
function hamster_cycle_look(Illuminate\Foundation\Application $app, Request $request): void
{
    $same = static fn (mixed $value) => is_object($value) ? $value === $app : $value;
    $router = $app['router'];
    hamster_note('sandbox', [
        'global' => Illuminate\Container\Container::getInstance() === $app,
        'facades' => Illuminate\Support\Facades\Facade::getFacadeApplication() === $app,
        'app' => $app['app'] === $app,
        'kernel' => $same(hamster_peek($app->make(KernelContract::class), 'app')),
        'router' => $same(hamster_peek($router, 'container')),
        'routes' => array_unique(array_map(
            static fn ($route) => $same(hamster_peek($route, 'container')),
            array_values($router->getRoutes()->getRoutes())
        )),
        'cache' => $same(hamster_peek($app['cache'], 'app')),
        'db' => $same(hamster_peek($app['db'], 'app')),
        'log' => $same(hamster_peek($app['log'], 'app')),
        'auth' => $same(hamster_peek($app['auth'], 'app')),
        'queue' => $same(hamster_peek($app['queue'], 'app')),
        'mail' => $same(hamster_peek($app['mail.manager'], 'app')),
        'notifications' => $same(hamster_peek($app[Illuminate\Notifications\ChannelManager::class], 'container')),
        'broadcasting' => $same(hamster_peek($app[Illuminate\Broadcasting\BroadcastManager::class], 'app')),
        'filesystem' => $same(hamster_peek($app['filesystem'], 'app')),
        'validator' => $same(hamster_peek($app['validator'], 'container')),
        'gate' => $same(hamster_peek($app[Illuminate\Contracts\Auth\Access\Gate::class], 'container')),
        'hub' => $same(hamster_peek($app[Illuminate\Contracts\Pipeline\Hub::class], 'container')),
        'view' => $same(hamster_peek($app['view'], 'container')),
        'view app' => $same($app['view']->shared('app')),
    ]);
    hamster_note('request', [
        'app' => $app['request'] === $request,
        'url' => hamster_peek($app['url'], 'request') === $request,
        'current' => $router->getCurrentRequest() === $request,
        'page' => Illuminate\Pagination\Paginator::resolveCurrentPage(),
        'path' => Illuminate\Pagination\Paginator::resolveCurrentPath(),
        'port' => $request->getPort(),
        'scheme' => $request->getScheme(),
        'root' => url('/'),
        'method' => $request->method(),
    ]);
    $connection = $app['db']->connection();
    hamster_note('left behind', [
        'config' => $app['config']->get('hamster.poison'),
        'locale' => [$app->getLocale(), $app['translator']->getLocale(), $app['translator']->getFallback()],
        'parsed keys' => count((array) hamster_peek($app['translator'], 'parsed')),
        'carbon' => [
            Carbon\Carbon::getLocale(), Carbon\CarbonImmutable::getLocale(),
            Carbon\CarbonPeriod::getLocale(), Carbon\CarbonInterval::getLocale(),
        ],
        'snake' => count(hamster_static(Illuminate\Support\Str::class, 'snakeCache')),
        'once' => hamster_static(Illuminate\Support\Once::class, 'instance') === null,
        'log' => $app['log']->sharedContext(),
        'log channel' => hamster_peek($app['log']->channel(), 'context'),
        'array cache' => $app['cache']->store('array')->get('hamster'),
        'session' => $app['session']->driver()->all(),
        'cookies' => count($app['cookie']->getQueuedCookies()),
        'user' => $app['auth']->hasUser(),
        'guards' => count((array) hamster_peek($app['auth'], 'guards')),
        'queries' => count($connection->getQueryLog()),
        'modified' => $connection->hasModifiedRecords(),
        'query hours' => (int) ($connection->totalQueryDuration() / 3_600_000),
        'scoped' => $app->make('hamster.scoped')->value ?? null,
        'mailers' => count((array) hamster_peek($app['mail.manager'], 'mailers')),
        'notification drivers' => count((array) hamster_peek($app[Illuminate\Notifications\ChannelManager::class], 'drivers')),
        'forced scheme' => hamster_peek($app['url'], 'forceScheme'),
        'vite' => count($app[Illuminate\Foundation\Vite::class]->preloadedAssets()),
        'endless built' => HamsterCycleEndless::$built > 0,
    ]);
}

function hamster_put(object $object, string $property, mixed $value): void
{
    for ($class = new ReflectionClass($object); ! $class->hasProperty($property); $class = $class->getParentClass());
    $class->getProperty($property)->setValue($object, $value);
}

function hamster_static(string $class, string $property): mixed
{
    return (new ReflectionClass($class))->getProperty($property)->getValue();
}

/** Dirties everything Octane promises to clean. */
function hamster_cycle_poison(Illuminate\Foundation\Application $app): void
{
    $app['config']->set('hamster.poison', 'left');
    $app->setLocale('vi');
    $app['translator']->setFallback('vi');
    $app['translator']->get('validation.accepted');
    Illuminate\Support\Str::snake('HamsterWheelPoison');
    once(static fn () => 'left');
    $app['log']->shareContext(['left' => true]);
    $app['log']->channel()->withContext(['left' => true]);
    $app['cache']->store('array')->put('hamster', 'left', 60);
    $app['session']->driver()->put('hamster', 'left');
    $app['cookie']->queue('hamster', 'left');
    $app['auth']->setUser(new Illuminate\Auth\GenericUser(['id' => 7]));
    $connection = $app['db']->connection();
    $connection->enableQueryLog();
    $connection->select('select 1');
    $connection->recordsHaveBeenModified();
    hamster_put($connection, 'totalQueryDuration', 7_200_000.0);
    hamster_put($app[Illuminate\Foundation\Vite::class], 'preloadedAssets', ['left' => []]);
    $app->make('hamster.scoped')->value = 'left';
    $app['mail.manager']->mailer('array');
    $app[Illuminate\Notifications\ChannelManager::class]->driver('mail');
    $app['url']->forceScheme('https');
    $app['validator']->make([], []);
    $app['view.engine.resolver']->resolve('php');
    $app['view.engine.resolver']->resolve('blade');
}

$client = new HamsterCycleClient();
$worker = new Laravel\Octane\Worker(new Laravel\Octane\ApplicationFactory($appPath), $client);
$worker->boot();
$app = $worker->application();

$app->scoped('hamster.scoped', static fn () => new stdClass());
$app->bind(HamsterCycleBound::class, static fn () => new HamsterCycleTerminable());
foreach (['queue', 'mail.manager', 'filesystem', 'validator', Illuminate\Contracts\Auth\Access\Gate::class,
    Illuminate\Contracts\Pipeline\Hub::class, Illuminate\Notifications\ChannelManager::class,
    Illuminate\Broadcasting\BroadcastManager::class, Illuminate\Foundation\Vite::class] as $service) {
    if ($scenario !== 'unwarmed') {
        $app->make($service);
    }
}
if ($scenario === 'listeners') {
    $app->instance(Inertia\ResponseFactory::class, new HamsterCyclePackage('inertia'));
    $app->instance(Livewire\LivewireManager::class, new HamsterCyclePackage('livewire'));
    $app->instance(Laravel\Scout\EngineManager::class, new HamsterCyclePackage('scout'));
    $app->instance(Laravel\Socialite\Contracts\Factory::class, new HamsterCyclePackage('socialite'));
}
$app['log']->channel()->getLogger()->pushProcessor(new HamsterCycleProcessor());
$app['db']->connection()->whenQueryingForLongerThan(3_600_000, static fn () => hamster_note('long queries'));
if ($scenario === 'unwarmed') {
    // Known to the container, but with no instance to take from it.
    foreach (['cookie', 'auth', 'session', 'cache', 'view', 'log', 'translator'] as $service) {
        $app->forgetInstance($service);
    }
}
// Sessions swept at random would make two runs differ.
$app['config']->set('session.lottery', [0, 100]);
if ($scenario === 'https') {
    $app['config']->set('octane.https', true);
}

$router = $app['router'];
$router->aliasMiddleware('endless', HamsterCycleEndless::class);
$look = static function (Request $request): string {
    hamster_cycle_look(app(), $request);
    hamster_cycle_poison(app());

    return 'seen ' . $request->path();
};
$router->get('/hamster/web', $look)->middleware(['web', 'endless:a,b', HamsterCycleTerminable::class]);
$router->get('/hamster/bound', $look)->middleware([HamsterCycleBound::class, 'endless']);
$router->get('/hamster/bare', $look);
$router->aliasMiddleware('closure', static fn (Request $request, Closure $next): mixed => $next($request));
$router->get('/hamster/closure', $look)->middleware('closure');
$router->get('/hamster/excluded', $look)->middleware(['web', 'endless'])->withoutMiddleware('endless');
$router->get('/hamster/fail', static fn () => throw new RuntimeException('the route failed'));
$router->get('/hamster/echo', static function (): string {
    echo 'printed ';

    return 'returned';
});
$router->get('/hamster/after', static function (): string {
    app()->terminating(static fn () => hamster_note('terminating callback', app('request')->path()));

    return 'after';
});
$router->get('/hamster/controller', HamsterCycleController::class)->name('hamster.controller');
$router->put('/hamster/put', static fn (Request $request) => $request->method() . $request->getContent());
$router->getRoutes()->refreshNameLookups();
if ($scenario === 'cached-routes') {
    // What `artisan route:cache` leaves an application with.
    $router->setCompiledRoutes($router->getRoutes()->compile());
}

$worker->onRequestHandled(static function (Request $request, object $response, object $sandbox): void {
    hamster_note('request handled callback', [$request->path(), $sandbox === app()]);
});

$events = $app['events'];
$names = [
    Events\RequestReceived::class, Events\RequestHandled::class, Events\RequestTerminated::class,
    Events\WorkerErrorOccurred::class, Illuminate\Foundation\Events\Terminating::class,
    Illuminate\Foundation\Http\Events\RequestHandled::class,
];
$listen = static function () use ($events, $names, $app): void {
    foreach ($names as $name) {
        $events->listen($name, static function (object $event) use ($name, $app): void {
            hamster_note('event ' . substr((string) strrchr($name, '\\'), 1), [
                property_exists($event, 'app') ? $event->app === $app : null,
                property_exists($event, 'sandbox') ? $event->sandbox === app() : null,
                property_exists($event, 'request') ? $event->request === app('request') : null,
                app()->getLocale(),
            ]);
        });
    }
};
if ($scenario === 'listeners') {
    $listen();
    // The next one stops the event, so the last is never called.
    $events->listen(Events\RequestReceived::class, static fn () => false);
    $events->listen(Events\RequestReceived::class, static fn () => hamster_note('never'));
}

$lifecycle = new HamsterLaravelLifecycle($app);
hamster_validate_octane_lifecycle($app);
hamster_resolve_octane_listeners($app);

if ($scenario === 'kernel-subclass') {
    $kernel = new class($app, $router) extends Illuminate\Foundation\Http\Kernel {
        protected $middleware = [HamsterCycleTerminable::class];

        public function terminate($request, $response)
        {
            hamster_note('own terminate');
            parent::terminate($request, $response);
        }
    };
    $app->instance(KernelContract::class, $kernel);
}
if ($scenario === 'duration') {
    $app['config']->set('app.timezone', 'Asia/Ho_Chi_Minh');
    $app->make(KernelContract::class)->whenRequestLifecycleIsLongerThan(-1, static function ($started, $request, $response): void {
        hamster_note('duration handler', [get_class($started), $started->timezoneName, $request->path(), $response->getStatusCode()]);
    });
}
if ($scenario === 'octane-route') {
    Laravel\Octane\Facades\Octane::route('GET', '/hamster/octane', static function (Request $request) {
        return new Symfony\Component\HttpFoundation\Response('octane ' . app('request')->path());
    });
}
if ($scenario === 'container-hooks') {
    $app->beforeResolving('cache', static fn () => hamster_note('cache is resolved'));
}

$cycle = null;
if ($mode !== 'octane') {
    $cycle = HamsterOctaneCycle::create($worker, $client, $reason);
    if ($cycle === null) {
        throw new RuntimeException("HamsterOctaneCycle cannot serve this application: {$reason}");
    }
}
$handler = $cycle ?? $worker;

if ($scenario === 'wildcard') {
    $events->listen('*', static function (string $name): void {
        if (! str_starts_with($name, 'Illuminate\\Log') && ! str_starts_with($name, 'Illuminate\\Cache')) {
            hamster_note('any event', $name);
        }
    });
}
if ($scenario === 'failing-terminate') {
    $app->terminating(static fn () => throw new RuntimeException('terminating failed'));
}
if ($scenario === 'failing-listener') {
    $events->listen(Events\RequestReceived::class, static fn () => throw new RuntimeException('listener failed'));
}

$requests = [
    ['GET', '/hamster/web?page=3'], ['GET', '/hamster/web'], ['GET', '/hamster/bare?page=x'], ['GET', '/hamster/bound'],
    ['GET', '/hamster/closure'], ['GET', '/hamster/excluded'], ['GET', '/hamster/fail'], ['GET', '/hamster/none'],
    ['GET', '/hamster/echo'], ['GET', '/hamster/after'], ['GET', '/hamster/octane'], ['PUT', '/hamster/put'],
    ['POST', '/hamster/put'], ['GET', '/hamster/controller'], ['GET', '/hamster/controller'], ['GET', '/hamster/web'],
];
foreach ($requests as $index => [$method, $uri]) {
    if ($index === 2 && $scenario === 'late-listener') {
        $listen();
    }
    if ($index === 2 && $scenario === 'fake-events') {
        // Past instance(), whose rebound callbacks may hold a finished sandbox.
        $fake = new class($events) extends Illuminate\Support\Testing\Fakes\EventFake {
            public function dispatch($event, $payload = [], $halt = false)
            {
                hamster_note('faked dispatch', is_object($event) ? get_class($event) : $event);

                return parent::dispatch($event, $payload, $halt);
            }
        };
        hamster_put($app, 'instances', ['events' => $fake] + (array) hamster_peek($app, 'instances'));
    }
    hamster_note("{$method} {$uri}");
    $server = $index % 2 === 0 ? [] : ['HTTP_HOST' => 'hamster.test', 'SERVER_PORT' => ''];
    $fields = $method === 'POST' ? ['_method' => 'PUT'] : [];
    $request = Request::create($uri, $method, $fields, [], [], $server, $method === 'PUT' ? ' body' : null);
    $level = ob_get_level();
    if ($mode === 'ahead') {
        // As the worker does while it waits for this request.
        $cycle->prepareNext();
        if ($scenario === 'plain' && hamster_peek($cycle, 'next') === null) {
            throw new RuntimeException('nothing was prepared');
        }
    }
    ob_start();
    $handler->handle($request, new RequestContext(['request' => $request]));
    $lifecycle->completeRequest();
    $printed = '';
    while (ob_get_level() > $level) {
        $printed = ob_get_clean() . $printed;
    }
    hamster_note('printed outside the response', $printed);

    // What the worker holds between two requests.
    $held = $app['request'];
    hamster_note('worker', [
        'global' => Illuminate\Container\Container::getInstance() === $app,
        'facades' => Illuminate\Support\Facades\Facade::getFacadeApplication() === $app,
        'request' => $held === $request,
        'current' => hamster_peek($app['router'], 'currentRequest') === null,
        'guards' => count((array) hamster_peek($app['auth'], 'guards')),
        'started' => hamster_peek($app->make(KernelContract::class), 'requestStartedAt') === null,
        'config' => $app['config']->get('hamster.poison'),
        'controller' => ($route = $app['router']->getRoutes()->getByName('hamster.controller')) === null
            || hamster_peek($route, 'controller') === null,
        'octane' => $app->resolved('octane'),
        'instances' => array_values(array_filter(
            array_keys((array) hamster_peek($app, 'instances')),
            static fn (string $name) => ! str_contains($name, '@anonymous')
        )),
        'engines' => array_keys((array) hamster_peek($app['view.engine.resolver'], 'resolved')),
    ]);
    unset($held, $request, $route);
}
hamster_note('done');
fwrite(STDOUT, "end\n");
