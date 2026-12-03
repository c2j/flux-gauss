# 审核环境构造说明（openGauss 5.0.0 · 16 存根闭包三级门禁）

> 适用：对 flux-gauss 转换产物做 **compile / `mvn test` / `mvn verify -Pintegration`** 三级门禁的本地审核与自验环境。
> 本文记录的是 2026-12-01/02 双引擎验收（PR#153/#154）中**实测踩过并确认**的坑，按步骤照做即可一次建成，不需要再调试。
> 每条规则后面标注了「为什么」——知道原因才不会在下次换个镜像版本时又掉进去。

---

## 0. 一页速查（TL;DR）

```bash
# 1) 起容器（密码必须满足复杂度策略；这是"初始密码"，后面还会改一次）
docker rm -f split16-gaussdb 2>/dev/null
docker run -d --name split16-gaussdb -p 127.0.0.1:5434:5432 \
  -e GS_PASSWORD='Init#Pass2026' -e GS_PORT=5432 -e GS_HOST_AUTH_METHOD=md5 \
  opengauss/opengauss:5.0.0 gaussdb
sleep 60   # 首次初始化约 45-60s；docker logs 里 $GAUSSLOG 警告无害

# 2) 密码改为 md5+sha256 双存储（关键，否则远程永远 Invalid password）
docker exec split16-gaussdb bash -c "printf 'ALTER SYSTEM SET password_encryption_type = 1;\n' > /tmp/s.sql && chown opengauss /tmp/s.sql && su opengauss -c 'export LD_LIBRARY_PATH=/usr/local/opengauss/lib; /usr/local/opengauss/bin/gsql -d postgres -p 5432 -f /tmp/s.sql' | grep ALTER; rm /tmp/s.sql"
docker restart split16-gaussdb && sleep 55

# 3) 解锁 → 重置为审核密码（顺序不能反；新密码不能与旧密码相同）
docker exec split16-gaussdb bash -c "printf 'ALTER USER gaussdb ACCOUNT UNLOCK;\nALTER USER gaussdb IDENTIFIED BY %sReview#2026OG%s;\n' \"'\" \"'\" > /tmp/s.sql && chown opengauss /tmp/s.sql && su opengauss -c 'export LD_LIBRARY_PATH=/usr/local/opengauss/lib; /usr/local/opengauss/bin/gsql -d postgres -p 5432 -f /tmp/s.sql' | grep -cE 'ALTER ROLE'; rm /tmp/s.sql"
# 期望输出 2

# 4) 从宿主机用 JDBC 验证（容器内 gsql 走 trust，不能用来验密码）
#    URL 必须写 localhost，不能写 127.0.0.1

# 5) 跑门禁
DB_PASSWORD='Review#2026OG' mvn test
DB_PASSWORD='Review#2026OG' mvn verify -Pintegration   # 不得加 -Dmaven.test.failure.ignore
```

---

## 1. 容器

| 项 | 值 | 为什么 |
|---|---|---|
| 镜像 | `opengauss/opengauss:5.0.0`（openGauss 9.2.4 协议） | 与 ogagila / verify16 基线一致 |
| 端口 | `127.0.0.1:5434 → 5432` | 避开本机 5432；只绑回环 |
| volume | 无（数据在容器内） | 审核环境可丢弃；但**容器重建 = schema 清零**，见 §6 |
| `GS_PASSWORD` | 必须含大写+小写+数字+特殊字符 | 否则 entrypoint 打印 `At least one uppercase, lowercase, numeric, special character.` 后 `Exited (1)` |
| `GS_HOST_AUTH_METHOD` | `md5` | 生成 `pg_hba.conf`：`host all all 0.0.0.0/0 md5` |

### 1.1 密码认证为什么总是失败（最重要的一个坑）

openGauss 5.0.0 镜像的初始密码按 **sha256** 存储，而 `pg_hba.conf` 对远程连接要求 **md5**。两者不匹配 → 任何远程 JDBC/gsql 连接都是 `FATAL: Invalid username/password,login denied.`，连续 10 次后 `FATAL: The account has been locked.`。

解决：`password_encryption_type = 1`（md5+sha256 双存储）**之后**再重置一次密码，让存储格式重新生成。步骤见 §0 第 2-3 步。

三条硬规则（都实测踩过）：

1. **先 UNLOCK 再 IDENTIFIED BY**。账号锁定状态下 `ALTER USER ... IDENTIFIED BY` 报 `The account has been locked.` 不生效。
2. **新密码不能等于旧密码**（`New password should not equal to the old ones.`），所以 `GS_PASSWORD` 与最终审核密码必须不同。
3. **容器内 `gsql -h 127.0.0.1` 命中 `127.0.0.1/32 trust` 规则，不校验密码**，用它"验证密码正确"是假阳性。验证必须从宿主机走 JDBC。

### 1.2 容器内 gsql 的调用方式

镜像里 `gsql` 不在 PATH，且需 `LD_LIBRARY_PATH`，必须以 `opengauss` 用户执行（`omm` 用户不存在）：

```bash
docker exec split16-gaussdb bash -c "su opengauss -c 'export LD_LIBRARY_PATH=/usr/local/opengauss/lib; /usr/local/opengauss/bin/gsql -d postgres -p 5432 -c \"<SQL>\"'"
```

多语句建议写成 `/tmp/x.sql`（`chown opengauss`）再 `-f` 执行，避免三层引号转义出错（`'` 在 `bash -c "..."` 内用 `printf %s'...'%s \"'\" \"'\"` 传）。

### 1.2b 一次性角色/Schema 隔离（多会话审核）

多审核方并行时，为每方建一次性角色 + 独立 schema（如 `it154r2` + `split16_r2b_py`）：

```sql
CREATE ROLE it154r2 LOGIN PASSWORD '<必须满足复杂度策略：大小写+数字+特殊字符>';
CREATE SCHEMA split16_r2b_py AUTHORIZATION it154r2;
```

两个实测坑：

1. **`ALTER ROLE ... PASSWORD` 可能因复杂度策略被拒绝但命令不报显式错误**——连续认证失败会把账号刷到锁定，IT 表现为"大量 error"（一行一条，极易误读为转换器缺陷）。建完角色立即用 JDBC 从宿主机验证一次连通。
2. **用 `application-integration.yml` 的 `currentSchema=<隔离 schema>`** 隔离表；`itest-schema.sql` 每用例自建 553 张表，跑完即可 `DROP SCHEMA ... CASCADE` 回收。

### 1.3 不要多会话共用一个账号密码不同的连库

并发 agent / 后台 `mvn` 残留进程用**旧密码**连库会把共享账号刷到锁定，让正在跑的验收全部 329 errors。症状：surefire 全红且 `Caused by: ... The account has been locked.`。排查：`ps aux | grep -E "java.*dest" `，`kill` 残留进程后再 UNLOCK。

多人/多会话审核时按审核方做法隔离：`CREATE ROLE it_xxx PASSWORD '...' ; CREATE SCHEMA split16_xxx AUTHORIZATION it_xxx;` 并在 `application-integration.yml` 的 `currentSchema` 指向该 schema。

---

## 2. JDBC 驱动与 pom

### 2.1 必须用 opengauss-jdbc，排除 pgjdbc

pgjdbc 对 openGauss 的 sha256 认证会报 SCRAM NPE / `Invalid username/password`。生成的 pom 在 `integration` profile 里要有：

```xml
<dependency>
  <groupId>org.opengauss</groupId><artifactId>opengauss-jdbc</artifactId>
  <version>5.0.0</version><scope>test</scope>
</dependency>
```

并在 surefire 插件配置里排除 pgjdbc（两者都提供 `org.postgresql.Driver`，类名相同不能共存）：

```xml
<classpathDependencyExcludes>
  <classpathDependencyExclude>org.postgresql:postgresql</classpathDependencyExclude>
</classpathDependencyExcludes>
```

检查方法：`mvn -Pintegration dependency:list | grep -iE "postgres|opengauss"` 应只看到 `org.opengauss:opengauss-jdbc:jar:5.0.0:test`。Python 引擎最新模板已自带；Rust 产物请核对 `classpathDependencyExcludes` 是否存在，缺则手动补。

### 2.2 连接 URL 用 `localhost`

`opengauss-jdbc 5.0.0` 对 IP 字面量报 `UnknownHostException: 127.0.0.1`，`application-integration.yml` 必须是 `jdbc:postgresql://localhost:5434/postgres?currentSchema=split16`（驱动类名仍是 `org.postgresql.Driver`，这是 openGauss 沿用的）。

### 2.3 密码传递

`password: ${DB_PASSWORD}` 从环境变量读取：`DB_PASSWORD='...' mvn verify -Pintegration`。密码含 `#`/`!` 时务必单引号。

---

## 3. 三级门禁的正确跑法

| 门禁 | 命令 | 通过标准 |
|---|---|---|
| 编译 | `mvn -q compile` | 输出无 `ERROR` |
| 单测 | `mvn test` | BUILD SUCCESS，`Tests run: N, Failures: 0, Errors: 0` |
| 集成 | `mvn verify -Pintegration` | BUILD SUCCESS，0F/0E |

**禁止** `-Dmaven.test.failure.ignore=true`：它让 BUILD SUCCESS 失去意义（审核方明确不认）。统计口径用 surefire 汇总：

```bash
grep -h "Tests run" target/surefire-reports/*.txt | awk -F'[:,]' '{r+=$2; f+=$4; e+=$6; s+=$8} END {print "run="r, "failures="f, "errors="e, "skipped="s}'
```

**绿灯 ≠ 验证价值**。除 0F/0E 外必须同时看：报告「测试有效性」的 **effective oracle**（enabled 方法中含 ≥1 条未门控断言的方法占比）、`skipped` 分布（assumption-abort / @Disabled 分列）、not-asserted。r2 轮曾出现 unit 0F/0E 但 8/9 的红是靠 `assumeTrue` 门控转绿、itest +30 用例而 executed 不变的情形。

---

## 4. `itest-schema.sql` 与序列

- 每次 `@BeforeEach` 执行 `classpath:itest-schema.sql`（纯 DDL，412+ 张表）。
- **序列 OID 失效**：同一连接反复 DROP/CREATE 序列后，驱动缓存的预编译语句报 `ERROR: could not open relation with OID xxxx`（SQLSTATE 29P04）。若出现，优先怀疑 schema 脚本在每次测试重建序列，而不是产物 bug。
- `$$ ... $$ DO` 块**不被 `ScriptUtils` 解析**，脚本会在此中止并掩盖后续数十个潜在失败。Rust 引擎 remote 模式已不再生成 `CREATE SEQUENCE`；若自行维护 schema 脚本，请用平铺 `CREATE SEQUENCE IF NOT EXISTS`。

---

## 5. 服务端日志取证

生成的 SQL 是否真的发到库、报了什么错，看容器内 pg_log，比猜快得多：

```bash
docker exec split16-gaussdb bash -c 'ls -t /var/lib/opengauss/data/pg_log/ | head -1'
# 日志名形如 postgresql-2026-12-01_164421.log
docker exec split16-gaussdb bash -c 'grep -E "ERROR|FATAL" /var/lib/opengauss/data/pg_log/<file> | grep -v "current transaction is aborted" | sort | uniq -c | sort -rn | head'
```

典型信号：`syntax error at or near "null"`（动态表名变量被插值成字面量 null）、`relation ... does not exist`（哨兵表名或 schema 漂移）、`Invalid username/password`（§1.1）、`The account has been locked.`（§1.3）。`docker logs` 里的 `$GAUSSLOG` / `Incorrect environment value` 警告无害。

---

## 6. 全新库 vs 累积库

容器重建会清掉历史累积的 schema/序列/角色。**在旧容器上跑出的 0F/0E 不能当作可复现结论**（PR#154 r1 即因此被审核方推翻）。规则：

- 验收结论必须标注容器是否为 fresh；
- devin / agent 自验若复用旧容器，复审时务必在 fresh 容器上复跑一次；
- 审核方的隔离角色/schema 用完请回收（见 §7）。

---

## 7. 回收

```bash
# 删审核方隔离对象（角色名/schema 名按实际替换）
docker exec split16-gaussdb bash -c "su opengauss -c 'export LD_LIBRARY_PATH=/usr/local/opengauss/lib; /usr/local/opengauss/bin/gsql -d postgres -p 5432 -c \"DROP SCHEMA split16_r2b_py CASCADE; DROP SCHEMA split16_r2b_probe CASCADE; DROP ROLE it154r2;\"'"
# 整体重置
docker rm -f split16-gaussdb   # 然后回到 §0
```

---

## 8. 审核前检查清单

- [ ] 容器 `Up`，端口 5434 可连，启动时间 ≥ 60s
- [ ] `password_encryption_type = 1`（`show password_encryption_type;`）
- [ ] 宿主机 JDBC 用审核密码连通两次（防"第一次 OK 第二次 Invalid"）
- [ ] 无残留 `java/mvn` 进程用旧密码连库（`ps aux | grep -E "java.*dest"`）
- [ ] 生成 pom：`opengauss-jdbc:5.0.0` 在 integration profile，pgjdbc 被 `classpathDependencyExcludes`
- [ ] `application-integration.yml`：`localhost:5434`，`currentSchema` 指向隔离 schema（多人时）
- [ ] 门禁命令不带 `-Dmaven.test.failure.ignore`
- [ ] 结论同时报告：0F/0E + effective oracle + skipped 分布 + 容器是否 fresh

---

## 关联

- 双引擎验收记录：PR#153（Rust）、PR#154（Python）；严格验收意见见各 PR 评论
- 跨引擎 P0：#155（`vSqlUsage` 条件丢失 / 谓词文本损坏）
- 保真与绿灯口径：#148、#149、#150、#152
