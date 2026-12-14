<?php

declare(strict_types=1);

final class FixtureApplication
{
    public int $bootstrapCount = 1;
    public int $requestCount = 0;
    /** The process that booted the application: under php.prefork, the parent. */
    public int $bootPid = 0;
}

$application = new FixtureApplication();
$application->bootPid = getmypid();
return $application;
