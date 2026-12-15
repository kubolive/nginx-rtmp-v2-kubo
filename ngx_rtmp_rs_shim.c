#include <ngx_config.h>
#include <ngx_core.h>

extern ngx_int_t ngx_rtmp_rs_ffi_init_process(void);
extern void ngx_rtmp_rs_ffi_exit_process(void);
extern void ngx_rtmp_rs_ffi_set_web_port(const char *arg);
extern void ngx_rtmp_rs_ffi_set_rtmp_port(const char *arg);
extern void ngx_rtmp_rs_ffi_set_data_dir(const char *arg);

static char *
ngx_rtmp_rs_cmd_web_port(ngx_conf_t *cf, ngx_command_t *cmd, void *conf)
{
    ngx_str_t *value = cf->args->elts;
    if (cf->args->nelts >= 2 && value[1].data != NULL) {
        ngx_rtmp_rs_ffi_set_web_port((const char *) value[1].data);
    }
    return NGX_CONF_OK;
}

static char *
ngx_rtmp_rs_cmd_rtmp_port(ngx_conf_t *cf, ngx_command_t *cmd, void *conf)
{
    ngx_str_t *value = cf->args->elts;
    if (cf->args->nelts >= 2 && value[1].data != NULL) {
        ngx_rtmp_rs_ffi_set_rtmp_port((const char *) value[1].data);
    }
    return NGX_CONF_OK;
}

static char *
ngx_rtmp_rs_cmd_data_dir(ngx_conf_t *cf, ngx_command_t *cmd, void *conf)
{
    ngx_str_t *value = cf->args->elts;
    if (cf->args->nelts >= 2 && value[1].data != NULL) {
        ngx_rtmp_rs_ffi_set_data_dir((const char *) value[1].data);
    }
    return NGX_CONF_OK;
}

static ngx_int_t
ngx_rtmp_rs_shim_init_process(ngx_cycle_t *cycle)
{
    return ngx_rtmp_rs_ffi_init_process();
}

static void
ngx_rtmp_rs_shim_exit_process(ngx_cycle_t *cycle)
{
    ngx_rtmp_rs_ffi_exit_process();
}

static ngx_command_t ngx_rtmp_rs_commands[] = {
    {
        ngx_string("rtmp_rs_web_port"),
        NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        ngx_rtmp_rs_cmd_web_port,
        0,
        0,
        NULL
    },
    {
        ngx_string("rtmp_rs_http_listen"),
        NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        ngx_rtmp_rs_cmd_web_port,
        0,
        0,
        NULL
    },
    {
        ngx_string("rtmp_rs_rtmp_port"),
        NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        ngx_rtmp_rs_cmd_rtmp_port,
        0,
        0,
        NULL
    },
    {
        ngx_string("rtmp_rs_listen"),
        NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        ngx_rtmp_rs_cmd_rtmp_port,
        0,
        0,
        NULL
    },
    {
        ngx_string("rtmp_rs_data_dir"),
        NGX_MAIN_CONF | NGX_DIRECT_CONF | NGX_CONF_TAKE1,
        ngx_rtmp_rs_cmd_data_dir,
        0,
        0,
        NULL
    },
    ngx_null_command
};

static ngx_core_module_t ngx_rtmp_rs_module_ctx = {
    ngx_string("rtmp_rs"),
    NULL,
    NULL
};

ngx_module_t ngx_rtmp_rs_module = {
    NGX_MODULE_V1,
    &ngx_rtmp_rs_module_ctx,
    ngx_rtmp_rs_commands,
    NGX_CORE_MODULE,
    NULL,
    NULL,
    ngx_rtmp_rs_shim_init_process,
    NULL,
    NULL,
    ngx_rtmp_rs_shim_exit_process,
    NULL,
    NGX_MODULE_V1_PADDING
};
