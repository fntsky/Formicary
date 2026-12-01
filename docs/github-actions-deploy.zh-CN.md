# 通过 GitHub Actions 自动部署 Chamber

Actions 在通过 CI 后提交完整 commit SHA。Formicary 校验 GitHub Actions 的 OIDC 令牌，再从配置的 GitHub 分支下载相同的 commit，并使用现有 Chamber 生命周期完成预检、切换和失败回滚。部署前旧版本继续提供已挂载的内容。切换期间，HTTP 服务会重启。

## 配置 Formicary

为部署端点配置公网 HTTPS；若使用反向代理，保留下面两个鉴权头，并使请求超时覆盖 Git 下载、构建和健康检查。反向代理和应用的日志都应省略鉴权头。GitHub Actions 的访问权限按 Chamber 授予。

在服务启动环境中设置 `FORMICARY_DEPLOY_CONFIG` 指向以下 TOML 文件。未设置时自动部署关闭。修改配置后重启 Formicary。

```toml
audience = "https://formicary.example.com"

[chambers.bird]
repository = "fntsky/angry-birds-fan-game"
repository_id = 1477577310
branch = "main"
workflow = ".github/workflows/deploy-chamber.yml"
```

`audience` 使用本实例的 HTTPS 基础 URL，不带末尾斜杠。通过 `gh api repos/OWNER/REPO --jq .id` 查询其他仓库的 ID。服务器需要安装 Git，并能访问 `github.com` 和 `token.actions.githubusercontent.com`。首次部署会创建受管布局。已经使用平铺目录的 Chamber 需先按[迁移说明](chamber.toml.zh-CN.md#版本升级与生命周期)纳入版本管理。

## 配置 Chamber 仓库

将部署 workflow 放在允许的路径下。对目标分支运行测试，再让部署 job 申请 `id-token: write`。私有仓库同时赋予部署 job `contents: read`，使用该 job 自带的短期 `GITHUB_TOKEN` 下载。设置仓库的 Actions 变量 `FORMICARY_URL`，值与服务器的 `audience` 一致。部署 job 按 Chamber 串行运行。

Formicary 只信任绑定的仓库、分支和 workflow。能修改该分支的人员可通过 Chamber 的 `prepare`、Job 或代理启动脚本在 Formicary 进程权限下运行代码，应将写权限限制给受信任的维护者。

## 部署接口

`POST /api/chambers/<name>/deploy` 接受 JSON `{"commit":"<40 位小写 SHA>"}`。使用 `Authorization: Bearer <GitHub OIDC token>`。私有仓库还需传 `X-Formicary-GitHub-Token: <GITHUB_TOKEN>`。Formicary 仅将后者提供给 Git 下载进程。

HTTP 200 返回 `commit` 和 `status`。状态可能是 `deployed`（已切换）、`unchanged`（已是该版本）或 `skipped`（分支 HEAD 与提交的 SHA 不同）。下载、预检或激活失败会返回非 2xx 和错误说明。若 HTTPS 请求中断，重新运行同一 commit 可检查版本是否已激活。GitHub Actions 可用返回值和 Formicary 日志中的 `run_id` 追踪部署。
