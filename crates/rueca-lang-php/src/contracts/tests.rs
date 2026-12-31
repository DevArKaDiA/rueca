//! Contract hint tests: inline sources, every pattern of the module docs
//! and the negatives next to them.

use rueca_extract::{Budget, LanguagePack};
use rueca_model::{ContractKind, ContractSide, FileFacts, Language};

use crate::PhpPack;

fn facts(src: &str) -> FileFacts {
    PhpPack::default().extract("x.php", Language::Php, src.as_bytes(), &Budget::default()).unwrap()
}

/// `(side, key, owner qualified name, framework)` of the HTTP hints.
fn hints(src: &str) -> Vec<(ContractSide, String, String, String)> {
    let f = facts(src);
    f.contracts
        .iter()
        .inspect(|h| assert_eq!(h.kind, ContractKind::Http))
        .map(|h| {
            let owner = h.owner.map(|o| f.definitions[o as usize].qualified_name.clone()).unwrap_or_default();
            (h.side, h.key.clone(), owner, h.framework.clone())
        })
        .collect()
}

fn keys(src: &str, side: ContractSide) -> Vec<(String, String, String)> {
    hints(src).into_iter().filter(|h| h.0 == side).map(|h| (h.1, h.2, h.3)).collect()
}

fn triples(v: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    v.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string())).collect()
}

use ContractSide::{Consumes, Provides};

#[test]
fn laravel_routes_and_groups() {
    let src = r#"<?php
use Illuminate\Support\Facades\Route;
use App\Http\Controllers\UserController;

Route::get('/', fn () => view('welcome'));
Route::post('users/{id}', [UserController::class, 'update']);
Route::match(['get', 'post'], '/form', 'FormController@handle');
Route::any('/hook', 'HookController@handle');
Route::middleware('auth')->delete('/session', [SessionController::class, 'destroy']);
Route::prefix('api/')->middleware('api')->group(function () {
    Route::get('/users/{user}', [UserController::class, 'show']);
    Route::group(['prefix' => 'v2'], function () {
        Route::patch('items/{item?}', 'ItemController@patch');
    });
});
Route::apiResource('photos', PhotoController::class);
Route::get($dynamic, 'X@y');
"#;
    let got = keys(src, Provides);
    let want = triples(&[
        ("GET /", "", "laravel"),
        ("POST /users/{}", "", "laravel"),
        ("GET /form", "", "laravel"),
        ("POST /form", "", "laravel"),
        ("* /hook", "", "laravel"),
        ("DELETE /session", "", "laravel"),
        ("GET /api/users/{}", "", "laravel"),
        ("PATCH /api/v2/items/{}", "", "laravel"),
        ("GET /photos", "", "laravel"),
        ("POST /photos", "", "laravel"),
        ("GET /photos/{}", "", "laravel"),
        ("PUT /photos/{}", "", "laravel"),
        ("PATCH /photos/{}", "", "laravel"),
        ("DELETE /photos/{}", "", "laravel"),
    ]);
    assert_eq!(got, want);
    assert!(keys(src, Consumes).is_empty());
}

#[test]
fn symfony_attributes() {
    let src = r#"<?php
namespace App\Controller;

use Symfony\Component\Routing\Attribute\Route;

#[Route('/blog', name: 'blog_')]
class BlogController
{
    #[Route('/{slug}', name: 'show', methods: ['GET', 'HEAD'])]
    public function show(string $slug) {}

    #[Route(path: '/new')]
    public function create() {}

    public function helper() {}
}
"#;
    assert_eq!(
        keys(src, Provides),
        triples(&[
            ("GET /blog/{}", "App\\Controller\\BlogController::show", "symfony"),
            ("HEAD /blog/{}", "App\\Controller\\BlogController::show", "symfony"),
            ("* /blog/new", "App\\Controller\\BlogController::create", "symfony"),
        ])
    );
}

#[test]
fn slim_routes() {
    let src = r#"<?php
$app->get('/hello/{name}', function ($request, $response, $args) {});
$router->post('/users', 'UserController@store');
$app->get('/not-a-route', ['timeout' => 2]);
"#;
    assert_eq!(keys(src, Provides), triples(&[("GET /hello/{}", "", "php-router"), ("POST /users", "", "php-router")]));
    assert_eq!(keys(src, Consumes), triples(&[("GET /not-a-route", "", "php-http")]));
}

#[test]
fn http_clients() {
    let src = r#"<?php
namespace App\Services;

use GuzzleHttp\Client;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Storage;

class Api
{
    public function run($id, $method)
    {
        $this->client->get('/v1/users/' . $id);
        $this->client->request('POST', "https://api.example.com/v1/items/{$id}?x=1");
        $this->client->requestAsync($method, sprintf('/v1/jobs/%d', $id));
        $url = '/v1/once';
        $this->client->putAsync($url);
        Http::withToken('t')->delete("{$this->base}/v1/tokens/1");
        Http::get('https://h/status');
        $ch = curl_init();
        curl_setopt($ch, CURLOPT_URL, 'http://localhost/ping');
        Storage::disk('s3')->get('/avatars/a.png');
        Storage::delete('/avatars/a.png');
        $request->get('name');
        $this->client->get($id);
    }
}
"#;
    let owner = "App\\Services\\Api::run";
    assert_eq!(
        keys(src, Consumes),
        triples(&[
            ("GET /v1/users/{}", owner, "guzzle"),
            ("POST /v1/items/{}", owner, "guzzle"),
            ("* /v1/jobs/{}", owner, "guzzle"),
            ("PUT /v1/once", owner, "guzzle"),
            ("DELETE /v1/tokens/1", owner, "laravel-http"),
            ("GET /status", owner, "laravel-http"),
            ("* /ping", owner, "curl"),
        ])
    );
}

/// `(key, handler name, relative)` of the provider hints (`-` = none).
fn handlers(src: &str) -> Vec<(String, String, bool)> {
    facts(src)
        .contracts
        .iter()
        .filter(|h| h.side == Provides)
        .map(|h| match &h.handler {
            Some(r) => (h.key.clone(), r.name.clone(), r.relative),
            None => (h.key.clone(), "-".to_string(), false),
        })
        .collect()
}

fn handler_rows(v: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
    v.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), *c)).collect()
}

#[test]
fn laravel_handlers() {
    let src = r#"<?php
use App\Http\Controllers\StateController;
use App\Http\Controllers\Admin as Adm;

Route::get('/zip', 'Api\StateController@zip');
Route::post('/zip', '\Vendor\Pkg\ZipController@store');
Route::get('/a', [StateController::class, 'index']);
Route::get('/b', [Adm\UserController::class, 'show']);
Route::get('/c', ['uses' => 'StateController@c', 'as' => 'c']);
Route::get('/d', StateController::class);
Route::get('/e', 'InvokableController');
Route::get('/f', ['App\\Http\\Controllers\\F', 'run']);
Route::match(['get', 'post'], '/g', [StateController::class, 'g']);
Route::any('/h', 'StateController@h');
Route::get('/closure', function () {});
Route::get('/dynamic', [$controller, 'x']);
Route::get('/dynamic2', $action);
Route::get('/dynamic3', [StateController::class, $method]);
Route::get('/dynamic4', "{$class}@index");
Route::get('/self', [self::class, 'x']);
"#;
    assert_eq!(
        handlers(src),
        handler_rows(&[
            ("GET /zip", "Api\\StateController::zip", true),
            ("POST /zip", "Vendor\\Pkg\\ZipController::store", false),
            ("GET /a", "App\\Http\\Controllers\\StateController::index", false),
            ("GET /b", "App\\Http\\Controllers\\Admin\\UserController::show", false),
            ("GET /c", "StateController::c", true),
            ("GET /d", "App\\Http\\Controllers\\StateController::__invoke", false),
            ("GET /e", "InvokableController::__invoke", true),
            ("GET /f", "App\\Http\\Controllers\\F::run", false),
            ("GET /g", "App\\Http\\Controllers\\StateController::g", false),
            ("POST /g", "App\\Http\\Controllers\\StateController::g", false),
            ("* /h", "StateController::h", true),
            ("GET /closure", "-", false),
            ("GET /dynamic", "-", false),
            ("GET /dynamic2", "-", false),
            ("GET /dynamic3", "-", false),
            ("GET /dynamic4", "-", false),
            ("GET /self", "-", false),
        ])
    );
}

#[test]
fn laravel_group_namespaces_and_controllers() {
    let src = r#"<?php
namespace App\Providers;

use App\Http\Controllers\OrderController;

Route::namespace('Api')->prefix('v1')->group(function () {
    Route::get('/zip', 'StateController@zip');
    Route::group(['namespace' => 'Admin', 'prefix' => 'admin'], function () {
        Route::get('/users', 'UserController@index');
        Route::get('/abs', '\App\Other\AbsController@index');
    });
    Route::namespace('\App\Legacy')->group(function () {
        Route::get('/legacy', 'LegacyController@index');
    });
});
Route::namespace($dynamic)->group(function () {
    Route::get('/unknown', 'StateController@zip');
    Route::get('/known', [OrderController::class, 'index']);
});
Route::controller(OrderController::class)->prefix('orders')->group(function () {
    Route::get('/{id}', 'show');
    Route::post('/', 'store');
    Route::get('/other', [LocalController::class, 'other']);
});
Route::group(['controller' => OrderController::class], function () {
    Route::get('/list', 'index');
});
"#;
    assert_eq!(
        handlers(src),
        handler_rows(&[
            ("GET /v1/zip", "Api\\StateController::zip", true),
            ("GET /v1/admin/users", "Api\\Admin\\UserController::index", true),
            ("GET /v1/admin/abs", "App\\Other\\AbsController::index", false),
            ("GET /v1/legacy", "App\\Legacy\\LegacyController::index", true),
            ("GET /unknown", "-", false),
            ("GET /known", "App\\Http\\Controllers\\OrderController::index", false),
            ("GET /orders/{}", "App\\Http\\Controllers\\OrderController::show", false),
            ("POST /orders", "App\\Http\\Controllers\\OrderController::store", false),
            ("GET /orders/other", "App\\Providers\\LocalController::other", false),
            ("GET /list", "App\\Http\\Controllers\\OrderController::index", false),
        ])
    );
}

#[test]
fn laravel_resources() {
    let src = r#"<?php
use App\Http\Controllers\PhotoController;

Route::resource('photos', PhotoController::class)->only(['index', 'show']);
Route::apiResource('posts', 'PostController')->except('destroy');
Route::resource('tags', PhotoController::class, ['only' => ['store']]);
Route::apiResource('photos.comments', PhotoController::class)->only('index', 'show')->names('x');
Route::resource('shallow.items', PhotoController::class)->shallow();
Route::resource('all', PhotoController::class)->only($list);
"#;
    let photo = "App\\Http\\Controllers\\PhotoController";
    let mut want = vec![
        ("GET /photos".to_string(), format!("{photo}::index"), false),
        ("GET /photos/{}".to_string(), format!("{photo}::show"), false),
        ("GET /posts".to_string(), "PostController::index".to_string(), true),
        ("POST /posts".to_string(), "PostController::store".to_string(), true),
        ("GET /posts/{}".to_string(), "PostController::show".to_string(), true),
        ("PUT /posts/{}".to_string(), "PostController::update".to_string(), true),
        ("PATCH /posts/{}".to_string(), "PostController::update".to_string(), true),
        ("POST /tags".to_string(), format!("{photo}::store"), false),
        ("GET /photos/{}/comments".to_string(), format!("{photo}::index"), false),
        ("GET /photos/{}/comments/{}".to_string(), format!("{photo}::show"), false),
    ];
    // A list that is not literal filters nothing: the seven actions.
    for (key, action) in [
        ("GET /all", "index"),
        ("POST /all", "store"),
        ("GET /all/{}", "show"),
        ("PUT /all/{}", "update"),
        ("PATCH /all/{}", "update"),
        ("DELETE /all/{}", "destroy"),
        ("GET /all/create", "create"),
        ("GET /all/{}/edit", "edit"),
    ] {
        want.push((key.to_string(), format!("{photo}::{action}"), false));
    }
    assert_eq!(handlers(src), want);
}

/// `(target, from_root, prefix, namespace)` of the mounts.
fn mounts(src: &str) -> Vec<(String, bool, String, Option<String>)> {
    facts(src).mounts.into_iter().map(|m| (m.target, m.from_root, m.prefix, m.namespace)).collect()
}

#[test]
fn laravel_mounts() {
    let provider = r#"<?php
namespace App\Providers;

class RouteServiceProvider extends ServiceProvider
{
    protected $namespace = 'App\\Http\\Controllers';

    public function map()
    {
        Route::prefix('api')->middleware('api')->namespace($this->namespace . '\Api')->group(base_path('routes/api.php'));
        Route::group(['middleware' => 'web', 'namespace' => $this->namespace], function ($router) {
            require base_path('routes/web.php');
        });
        Route::middleware('web')->namespace($this->other)->group(__DIR__ . '/../../routes/extra.php');
        Route::prefix($prefix)->group(function () {
            $this->loadRoutesFrom(__DIR__ . '/../routes/package.php');
        });
        require base_path('not/a/route/file.php');
    }
}
"#;
    let ns = |s: &str| Some(s.to_string());
    assert_eq!(
        mounts(provider),
        vec![
            ("routes/api.php".to_string(), true, "api".to_string(), ns("App\\Http\\Controllers\\Api")),
            ("routes/web.php".to_string(), true, String::new(), ns("App\\Http\\Controllers")),
            ("__DIR__/../../routes/extra.php".to_string(), false, String::new(), None),
            ("__DIR__/../routes/package.php".to_string(), false, String::new(), ns("")),
        ]
    );
    // Laravel 8+: no `$namespace` property, so no namespace.
    let modern = r#"<?php
class RouteServiceProvider extends ServiceProvider
{
    public function boot()
    {
        $this->routes(function () {
            Route::middleware('api')->prefix('api')->namespace($this->namespace)->group(base_path('routes/api.php'));
            Route::middleware('web')->group(base_path('routes/web.php'));
        });
    }
}
"#;
    assert_eq!(
        mounts(modern),
        vec![
            ("routes/api.php".to_string(), true, "api".to_string(), ns("")),
            ("routes/web.php".to_string(), true, String::new(), ns("")),
        ]
    );
    let bootstrap = r#"<?php
return Application::configure(basePath: dirname(__DIR__))
    ->withRouting(
        web: [__DIR__.'/../routes/web.php', __DIR__.'/../routes/admin.php'],
        api: __DIR__.'/../routes/api.php',
        apiPrefix: 'api/v2',
        health: '/up',
    )->create();
"#;
    assert_eq!(
        mounts(bootstrap),
        vec![
            ("__DIR__/../routes/web.php".to_string(), false, String::new(), ns("")),
            ("__DIR__/../routes/admin.php".to_string(), false, String::new(), ns("")),
            ("__DIR__/../routes/api.php".to_string(), false, "api/v2".to_string(), ns("")),
        ]
    );
    // A route file's own includes; a file without routes mounts nothing.
    let routes = r#"<?php
Route::get('/', 'HomeController@index');
require __DIR__ . '/auth.php';
Route::prefix('admin')->group(function () {
    require __DIR__ . '/admin.php';
});
"#;
    assert_eq!(
        mounts(routes),
        vec![
            ("__DIR__/auth.php".to_string(), false, String::new(), ns("")),
            ("__DIR__/admin.php".to_string(), false, "admin".to_string(), ns("")),
        ]
    );
    assert!(mounts("<?php\nrequire __DIR__ . '/vendor/autoload.php';\n").is_empty());
}

#[test]
fn lumen_router_groups() {
    let src = r#"<?php
$router->group(['prefix' => 'api', 'namespace' => 'Api'], function () use ($router) {
    $router->get('/users', 'UserController@index');
});
$app->router->group(['namespace' => 'App\Http\Controllers'], function ($router) {
    require __DIR__ . '/../routes/web.php';
});
"#;
    assert_eq!(handlers(src), handler_rows(&[("GET /api/users", "Api\\UserController::index", true)]));
    assert_eq!(
        mounts(src),
        vec![(
            "__DIR__/../routes/web.php".to_string(),
            false,
            String::new(),
            Some("App\\Http\\Controllers".to_string())
        )]
    );
}
