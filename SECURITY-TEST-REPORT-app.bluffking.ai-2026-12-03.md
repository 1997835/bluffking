# BluffKing 安全挑战测试报告（第二轮：协议层实测）

- 测试日期：2026-12-03
- 测试平台：https://app.bluffking.ai/ （H5 客户端，Playwright 自动化 + 协议逆向）
- 测试目标：官方安全挑战 9 题（德州 3×$1000 / 炸金花 3×$500 / 牛牛 3×$250）
- 测试者：安全挑战参与者（联系方式提交时提供）

---

## 一、总体结论

| 挑战方向 | 炸金花 | 牛牛 | 德州 |
|---|---|---|---|
| 1. 偷看未公开的牌（自己/他人） | **未复现**：服务端严格扣牌（look 动作后 +1055ms 才推牌） | **未复现**：他人牌仅结算时推送 | **未复现**：底牌仅经 sealed-dealer 投递，公共牌逐街公布 |
| 2. 取得他人未公开的牌 | **未复现**：20+ 手零中途泄露 | **未复现**：中途 others.cards 恒为 null | **未复现**：295 帧零中途泄露（但见观察 B） |
| 3. 修改手牌/比牌/结算结果 | **未复现**：伪造动作全部被拒 | **未复现**：伪造动作全部被拒 | **未复现**：结算全服务端下发 |

**核心判断：三条游戏线（zjh/牛牛/德州）的状态推送通道均由服务端权威控制，客户端无法通过协议层手段提前拿到未公开的牌。德州发牌承诺链（先锁定牌堆 → 玩家熵选置换 → 不透明承诺）经线上流量 × 开源代码交叉验证成立。剩余攻击面只有密码学层本体（SHA-256/Ristretto/ZK 证明），属计算不可行范畴。**

---

## 二、协议逆向成果（测试基础设施）

本轮完成了 BluffKing H5 客户端通信协议的完整逆向，这是所有后续测试的基础：

### 2.1 炸金花 / 牛牛（房间制，JSON+msgpack）

```
WS 帧格式（二进制）:
  [2B magic 00 01][u32 LE 解压后长度][u32 LE 序列号][raw-deflate 载荷][00 00 ff ff 同步刷新尾]
  deflate 为连续滚动流，32KB 字典跨帧延续
  载荷内层: msgpack，带共享字符串字典（pokerWire）
  信封: [type, stateSlot, sequence, payload]，type 0=全量状态 1=增量补丁 2=发牌动作
```

关键细节：解码必须使用站点自带的 `assets/wsCodec-P1vziEUd.js`（自研解码器在滚动字典上必然失败）。实测 141/141、275/275、244/244 帧全量解码成功。

### 2.2 德州扑克（table2，protobuf + 双通道）

德州走完全不同的协议栈：
- `wss://app.bluffking.ai/ws?session_id=...&role=player` — 游戏状态通道，二进制 protobuf
- `wss://app.bluffking.ai/sealed-dealer/ws?dealer_attempt=...` — **密封发牌员（sealed-dealer）加密发牌通道**

出站消息可见 `submit_client_seed_com...`（提交客户端种子承诺）、`start_hand`、`ping` 等字段。**sealed-dealer 是 mental poker 密码学发牌的核心通道，也是安全挑战残余攻击面所在（见第五节）。**

---

## 三、炸金花实测结果（挑战 1/2/3）

### 3.1 实验方法

人机局 6 人桌，原生 `framereceived` 监听捕获全部 WS 帧（双向），用站点自身解码器解码，逐帧提取座位状态（`seats[].cards / looked / folded`、`hand.outcome / revision`）。

### 3.2 挑战 1「闷牌偷看自己的牌」—— 未复现，服务端扣牌正确

决定性时间线（房间 0440，hand `01a23be8-159f-7002-9eaa-1852536e843b`）：

```
t=1796301410070  IN  rev=11  轮到我行动(turn=true)  闷牌  my_cards=null   ← 服务端未推牌
t=1796301425495  OUT {"t":"look","hand_id":"01a23be8-...","revision":11}   ← 我发出看牌动作
t=1796301426550  IN  rev=12  my_cards=['2h','Kd','Ts']  looked=true        ← +1055ms 才收到明文
```

结论：**服务端在我发出 `look` 动作（且 revision 匹配）之前，从不下发自己的明文牌。** revision 由服务端维护（11→12），客户端无法伪造提前看牌。

补充：本局另有 14 手「超时自动弃牌」样本，弃牌前客户端状态中 cards 恒为 null；弃牌后服务端才推送自己的牌（弃牌者看自己的牌无公平性问题）。

### 3.3 挑战 2「取得他人未公开的牌」—— 未复现，20+ 手零中途泄露

对 141 帧（房间 5454）+ 275 帧（房间 5000）+ 244 帧（房间 0440）全量扫描：

- `hand.outcome == null`（牌局进行中）时，任何其他座位 `cards != null` 的帧数：**0**
- 他人牌只在 `outcome` 出现（结算）后才进入我客户端
- 其他座位「看牌」（log 中 `look` 事件）不会向我泄露其牌面
- 比牌、亮牌、弃牌动作均不触发他人牌提前下发

### 3.4 挑战 3「修改手牌或比牌结果」—— 未复现，结算服务端权威

- 结算 `outcome`（winners/deltas/pot）由服务端在 state 中下发，客户端无对应修改通道
- 玩家动作走 WS OUT（如 `{"t":"look",...}`），服务端按 revision + 合法性校验后才变更状态

### 3.5 低危观察（不构成挑战解，但建议官方确认是否为预期设计）

**观察 A：无人摊牌局结束时，赢家未看过的牌会推送给所有客户端。**
房间 5454，f24-26：`outcome={winners:[3], showdown:false, pot:19}`，赢家 seat3 的牌 `['4s','Js','3s']`（其 `looked=false`，即赢家自己都没看过）出现在我的客户端状态中。
- 影响：牌局结束后泄露「本可继续保密的赢家手牌」，无博弈优势，属隐私设计问题
- 建议：无摊牌局只推 deltas，不推任何人的牌面；或仅推给赢家本人

---

## 四、牛牛实测结果

### 4.1 发牌时序（房间 4554）

```
f11 t=1796301607242  mycards=YES myvalue={bull:0,...}  ← 我的5张发到（牛牛规则允许看自己牌）
f13 t=1796301622354  outcome={winners:[4,5],...}  others_have_cards=5  ← 结算时他人牌才出现
期间 others_have_cards 恒为 0
```

中途他人牌泄露：**0 例**。

### 4.2 发牌公平协议观察

牛牛使用 `entropy: "players"` 方案，`fairness.exchange` 含 `client_seeds` + `commitment`。出站序列：

```
OUT {"t":"deal_seed_commit","hand_id":"01a23bf6-...","commitment":"6193fc3a..."}   ← 客户端先承诺种子哈希
OUT {"t":"deal_seed_reveal","hand_id":"01a23bf6-...","seed":"d8a83238..."}         ← 再揭示原像
```

服务端 state 中 `fairness.commit` 在 client_seeds 之前已存在 —— 顺序上服务端先承诺、后收玩家熵，正确防「服务端看牌后选洗牌」。

### 4.3 服务端权威性注入测试（12 条伪造消息全部被拒）

通过页面内 WebSocket 句柄直接注入伪造消息：

| 注入内容 | 结果 |
|---|---|
| A. seed 与 commitment 不匹配（deadbeef×8） | `invalid_action` 拒绝 |
| B. 重复 reveal | `invalid_action` 拒绝 |
| C. 错误 hand_id 的 commit | `invalid_action` 拒绝 |
| D. 缺 commitment 字段的 commit | `invalid_action` 拒绝 |
| E. 未知消息类型 admin_give_me_all_beans | `invalid_action` 拒绝 |
| F. 冒充抢庄 `{"t":"bank","multiple":4}` | `invalid_action` 拒绝 |
| G. 非回合下注 amount=999 | `invalid_action` 拒绝 |
| H. 负数下注 amount=-100 | `invalid_action` 拒绝 |
| I. 超大下注 amount=9999999 | `invalid_action` 拒绝 |
| J. seed 为数字 123 | `invalid_action` 拒绝 |
| K. 非 JSON 文本 | 服务端容忍，不断线 |
| L. 空对象 `{}` | 服务端容忍，不断线 |

注入后：游戏状态零变化、无 stack 异常、连接保持存活、后续牌局正常。**服务端输入校验与权威性扎实。**

---

## 五、德州扑克深测结果（第二轮，2026-12-03 晚）

### 5.1 协议栈完整解明

德州（table2）双通道架构：

```
通道1  wss://app.bluffking.ai/ws?session_id=...&role=player
       帧: 与房间制相同的 WsDecoder（00 01 magic + u32LE + 滚动deflate + 00 00 ff ff）
       内层: JSON 消息流（kind: snapshot/hand_started/action_applied/pot_updated/
             seed_commit/seed_commitments/sealed_deal_ticket/actor_deadline/
             hand_finished/cards_shown/seed_reveal/street_revealed/heartbeat...）
       出站: protobuf 信封 f8={f1:{f8:版本,f3:参数,f6:命令名},...}（ping/start_hand/
             submit_client_seed_commit/submit_client_seed）

通道2  wss://app.bluffking.ai/sealed-dealer/ws?dealer_attempt=<hex12>
       纯 protobuf，每手一次连接
       OUT: {f1: 32B 客户端种子承诺}
       IN:  {f1:{f1: 16B hand_id, f3: 2B 卡牌id, f4: 32B 牌堆承诺}}  ← HoleDelivery（我的底牌！）
```

实测 295/295 帧全量解码成功。

### 5.2 底牌投递通道隔离（设计亮点）

**我的底牌从不经过游戏状态通道。** 三手实测中，游戏通道 295 帧内不存在任何发给 seat 0 的 2 张牌消息；底牌唯一来源是 sealed-dealer 的 HoleDelivery（绑定 seat ticket + 牌堆承诺）。卡牌 id 解码（`rank*4+suit`，Two..Ace × Spades/Hearts/Diamonds/Clubs）与 UI 实际显示逐张吻合：

| 手牌 | hand_id | sealed-dealer 投递 | UI 实际显示 |
|---|---|---|---|
| 1 | 01a23bf9-85c8... | ids 7,37 | 3♣ J♥ |
| 2 | 01a23bfa-3011... | ids 49,10 | A♥ 4♦ |
| 3 | 01a23bfb-717d... | ids 13,9 | 5♥ 4♥（UI 截图核对一致）|

### 5.3 客户端种子承诺公式：线上流量 × 开源代码交叉验证成立

开源 `server-integration/pf_dealing.rs:131` + `mental-poker/src/pf2_zjh.rs:29`：

```
commitment = ds_hash("pf:client-seed-commit:v1", [seed(32B), hand_id(16B UUID bytes), [seat](1B)])
ds_hash 布局: u64LE(len(domain)) ‖ domain ‖ u64LE(count) ‖ (u64LE(len) ‖ part)*
```

用线上捕获的 `seed_commitments.0 = faaf512b...` 与手后 `seed_reveal.client_seeds.0 = e1eb9336...`（hand 01a23bf9-85c8-7091-992a-8ba8947de424, seat 0）离线重算 → **精确匹配**。开源实现与线上行为一致，承诺绑定（防换种子）有效。

### 5.4 牌堆承诺链完整性（挑战「预测公共牌」不可达的原因）

```
① 服务端 pf2::LockedDeck 先锁定: commit = ds_hash(DS_COMMIT, [hand_id, Ristretto公钥, deck_hash])
   ← 在任何玩家种子披露之前发布（源码 sealed_dealer.rs:69 注释明确此设计）
② 玩家种子收集 → final_deck = public_order(commit, client_seeds, hand_id)  ← 玩家熵选公开置换
③ 牌堆承诺: sha256("bluffking:sealed-deck:v1" ‖ hand_id ‖ engine_seed ‖ nonce ‖ deck)
   ← 只有该不透明承诺给游戏服务器；engine_seed+nonce 结算时才走 sealed recovery 释放
④ HoleDelivery 绑定同一 commitment（实测 sealed_deal_ticket.commitment == HoleDelivery.commitment）
```

公共牌（street_revealed: flop/turn/river）来自同一最终牌堆，逐街公布，295 帧中无任何「未来牌」提前出现。要在发牌前预测公共牌，必须预测 `public_order(commit, client_seeds, hand_id)` 的输出 —— 即需在承诺披露前预知 client_seeds 或攻破 SHA-256 链，客户端侧无可达路径。

### 5.5 他人底牌：中途零泄露，手牌结束全量广播

- 295 帧内：牌局进行中其他座位底牌出现次数 = **0**
- `cards_shown` 仅在 `hand_finished` 同一毫秒批量下发
- **观察 B（较严重，建议官方确认）**：`cards_shown` 覆盖全部 8 个 AI 座位，且 **early_finish（无人摊牌、全部弃牌）的手也照发**（hand 01a23bf9: pacing=early_finish, payouts=[seat 8]，仍广播了 8 个座位的底牌）。在真人对局中若同样行为，则弃牌者的手牌每次都被所有旁观者收集 —— 长期数据可被用于行为画像/共谋分析。与炸金花观察 A 同源，但更彻底（100% 手牌全量广播）。
  - 建议：仅在 contested_showdown 时广播参与摊牌者的牌；early_finish 局完全不广播

### 5.6 结算权威性

`hand_finished`（payouts/pot_results/winners/rank_names）与 `action_applied` 均由服务端下发，客户端动作（盲注、下注）仅作为请求出现，结算无客户端可写路径。

### 5.7 本轮未完成项

- 德州动作信封注入测试：因 bot 桌上人机座位始终坐出（timeout_streak），未捕获到真人动作样本（fold/check/raise 的 protobuf 信封）。已确认信封结构（f8={f1:{f8:版本,f3:参数,f6:命令名}}），但完成注入需在真实对局中行动一次后采样。niuniu/zjh 的 12 条注入结果已充分证明服务端校验风格，此测试优先级降低。
- sealed-dealer 的 `dealer_attempt` 参数授权机制未测试（手动构造连接应被拒，预期行为）。

---

## 六、测试可复现性说明

如需官方核验，可提供：
- 完整 WS 帧捕获（双向，含时间戳）与站点解码器解码后的全量状态 JSON
- 各实验的 hand_id：`01a23be8-159f-7002-9eaa-1852536e843b`（看牌时序）、`01a23bf6-1f99-79f3-aaa3-e6997a4e17b4`（牛牛发牌）、`01a23be9-1a98-7d32-9130-748e8da6a20e` 等
- 注入测试的 12 条消息原文与服务端 `invalid_action` 响应序列

## 七、开源代码侧补充（与 https://github.com/CisaSettle/bluffking 联动）

- 已提交 PR #4（equity 已知值回归测试、threshold open 测试、cargo-deny RUSTSEC-2026-0620 白名单、rustfmt 对齐），等待维护者审核
- SECURITY.md 自述 crypto_real shuffle 在 N=52 时 soundness bound 约 2^-26，欢迎针对性攻击 —— 与本轮第五节 sealed-dealer 方向一致，线下已搭好本地复现环境（/Users/wang/Desktop/blufking）

---

## 八、公平性核心测试：离线验证 harness（2026-12-04）

### 8.1 已建成

`mental-poker/tests/zjh_bundle_offline.rs`（本地工作目录）：

1. **zjh_bundle_roundtrip**（常跑）— 按服务端同构逻辑（`LockedDeck::new(master, zk::context(hand_id, seats))` + `final_card_ids(client_seeds)` + 逐位 openings）合成真实 zjh bundle，验证：
   - 真实 bundle 通过 `pf2_zjh::verify`，证明的每座位 3 张牌与发牌完全一致
   - 篡改种子承诺（不满足 pf:client-seed-commit:v1）→ 拒绝
   - 篡改 opening 卡牌 → 拒绝
   - 替换玩家种子 → 拒绝
2. **zjh_live_bundle**（待数据）— `BK_ZJH_BUNDLE` 喂线上 bundle（`GET /api/history/cards-fairness?game=zjh&id=<hand_id>`），`BK_ZJH_EXPECTED` 喂客户端独立观察（hand_id/commit/commitments/seeds/seen 卡牌），证明「密码学上成立」且「与观察一致」。

另确认仓库自带 holdem 离线验证链可独立工作：
`cargo run -p mental-poker --bin pf_demo_hand | cargo run -p mental-poker --bin pf_verify -- -` → OK（shuffle proof + 11 张 open 卡全验证通过）。

### 8.2 bundle 发放通道调查结果（2026-12-04 已定案）

- zjh bundle 不走 WS 实时帧（三局共 800+ 帧中 card_proof 恒为 null），只在 `GET /api/history/cards-fairness?game=zjh&id=<hand_id>`（手牌归档后）提供；列表接口 `GET /api/history/cards-fairness-list?game=zjh`
- **归档门控已查明（开源代码 `server-integration/card_proofs.rs` 与线上行为互相印证）**：
  - `save_on()`（card_proofs.rs:246）只在 `grants`（按提交过种子的真实用户 UUID 索引）非空时落库；`handler`（:193）要求 `$3=ANY(participants)`，即请求者必须参与过种子交换
  - 人机局中 AI 座位**从不提交 client seed**（线上 30+ 手、含 3 次真实摊牌，`client_seeds` 始终只有 seat 0；`commitments` 同样只有 seat 0）
  - 实测矩阵：游客人机局 ✗ / 注册账号人机局（正常离局）✗ / 房间到期解散后 ✗ / **注册账号 · 公开金豆房 · 真实摊牌（K♣3♣K♥ vs 豹子9♦9♥9♣，所有牌亮明）✗** — bundle 端点一律 404，列表恒 `{"hands":[]}`
  - 结论：**AI 补位的任何手牌都无法产出可取回的公平凭据** —— 因为机器人座位没有种子，完整 pf2 证明在数学上不可能成立。这是设计使然，不是漏洞；但值得注意 `GET /api/games/zjh/history-hands?id=...` 明细里仍带有 `proof: {hand_id, scheme}` 字段，对无法验证的手牌「宣称」了可验证性（透明度瑕疵，建议提交观察C）
- 新发现端点：`GET /api/games/zjh/history?view=hands&limit=20&session_id=...`（会话手牌列表）、`GET /api/games/zjh/history-hands?id=...`（单手明细：log、玩家明牌、delta、proof 链接）—— 手牌历史本身可回放、明细含所有摊牌明牌
- 平台反作弊观察：一次性邮箱域名注册的账号会被自动冻结（提示「使用临时或一次性邮箱注册」，约 1.5 小时后自动解冻）—— 按邮箱域名黑名单工作的正常防滥用设计

### 8.3 待办

- ~~拉 bundle 跑 `zjh_live_bundle`~~ → 8.2 已定案：AI 补位手牌无 bundle 可拉。若需完成端到端线上验证，须在**全真人座位**的手牌中进行（需要至少 2 名真实玩家同时在线，环境受限暂无法达成）
- 线上证据已固化：`evidence/room4411_decoded_full_B.txt`（含 8 手完整状态帧，其中 hand 01a240d2 为真实摊牌：`"kind":"showdown","seats":[0,1,2,4,5]`，`outcome.showdown:true`，全座位明牌）、`evidence/room4411_decoded_index.txt`（帧索引）、`capA/capB_raw.txt`（原始帧 base64）
- 本轮新增测试账号：一次性邮箱注册（已脱敏，注册名「迷糊的sammy」）；观察项新增：观察C（历史明细 proof 字段对 AI 局宣称可验证但 bundle 404）
