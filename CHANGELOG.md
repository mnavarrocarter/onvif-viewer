# Changelog

## [0.3.0](https://github.com/mnavarrocarter/onvif-viewer/compare/v0.2.0...v0.3.0) (2026-12-21)


### Features

* **gtk:** add a collapsible camera sidebar ([#86](https://github.com/mnavarrocarter/onvif-viewer/issues/86)) ([54db562](https://github.com/mnavarrocarter/onvif-viewer/commit/54db562a190268a2193907f5c3b645bb68fd51a6))
* **gtk:** adopt the new tile and dialog styling ([#89](https://github.com/mnavarrocarter/onvif-viewer/issues/89)) ([ad46237](https://github.com/mnavarrocarter/onvif-viewer/commit/ad46237f6f3bb250a5bef06b5dc63b93ccd05c0d))
* **gtk:** click a camera to view it full screen ([#78](https://github.com/mnavarrocarter/onvif-viewer/issues/78)) ([9d11289](https://github.com/mnavarrocarter/onvif-viewer/commit/9d11289a832e8914868692807c77ac93d9d0ca50))
* **gtk:** zoom video with the wheel and +/- while PTZ is on ([#87](https://github.com/mnavarrocarter/onvif-viewer/issues/87)) ([a2d5c38](https://github.com/mnavarrocarter/onvif-viewer/commit/a2d5c3849265d3d9448a29a07576930a8e17f3d8))
* **macos:** add camera list and add camera sheet ([#99](https://github.com/mnavarrocarter/onvif-viewer/issues/99)) ([2719a4d](https://github.com/mnavarrocarter/onvif-viewer/commit/2719a4d5d26eae7ee48ccf8032034a05aa820d58))
* **macos:** add full screen and feed windows ([#105](https://github.com/mnavarrocarter/onvif-viewer/issues/105)) ([01b58f5](https://github.com/mnavarrocarter/onvif-viewer/commit/01b58f5e48d94a0a39ed10b446904e314cb704ea))
* **macos:** add pan, tilt and digital zoom ([#103](https://github.com/mnavarrocarter/onvif-viewer/issues/103)) ([b5c288a](https://github.com/mnavarrocarter/onvif-viewer/commit/b5c288acff3e2a9471096a5e26f5fc218d327b4a)), refs [#66](https://github.com/mnavarrocarter/onvif-viewer/issues/66)
* **macos:** add snapshot and recording ([#104](https://github.com/mnavarrocarter/onvif-viewer/issues/104)) ([d855039](https://github.com/mnavarrocarter/onvif-viewer/commit/d855039508d7811f4551897df94ea111bf5b0e00))
* **macos:** add the camera grid and collapsible sidebar ([#102](https://github.com/mnavarrocarter/onvif-viewer/issues/102)) ([8a00163](https://github.com/mnavarrocarter/onvif-viewer/commit/8a001639b646cd5601720620dfcd727483d49f83))
* **macos:** play a camera with VideoToolbox ([#101](https://github.com/mnavarrocarter/onvif-viewer/issues/101)) ([68f3967](https://github.com/mnavarrocarter/onvif-viewer/commit/68f3967d29245ffd043996f230a63ff9d6d912e3))


### Bug Fixes

* **recording:** keep every track when rtspsrc reports all pads ([#107](https://github.com/mnavarrocarter/onvif-viewer/issues/107)) ([5bd1148](https://github.com/mnavarrocarter/onvif-viewer/commit/5bd1148aaf51d3f2962479fb580dface36f734b7))

## [0.2.0](https://github.com/mnavarrocarter/onvif-viewer/compare/v0.1.0...v0.2.0) (2026-12-06)


### Features

* **web:** harden the LAN viewer and add a listen address option ([#44](https://github.com/mnavarrocarter/onvif-viewer/issues/44)) ([09af332](https://github.com/mnavarrocarter/onvif-viewer/commit/09af3322dce970c754ba0fa78a65962cf205dfe6))


### Bug Fixes

* harden ONVIF connections and desktop pan/tilt ([#43](https://github.com/mnavarrocarter/onvif-viewer/issues/43)) ([93aba57](https://github.com/mnavarrocarter/onvif-viewer/commit/93aba577f82c7e7bbca6db7c4ab7a5176f44d8a7))
* reconnect streams, start media at keyframes, idle hidden tiles ([#42](https://github.com/mnavarrocarter/onvif-viewer/issues/42)) ([fc66ffe](https://github.com/mnavarrocarter/onvif-viewer/commit/fc66ffea0b80c552479f7345a6b7139c9a59e54d))
* **recording:** finalize, clean up and stop recordings reliably ([#41](https://github.com/mnavarrocarter/onvif-viewer/issues/41)) ([bd48d62](https://github.com/mnavarrocarter/onvif-viewer/commit/bd48d62e6a81ed67fa828c20d589cdff36860676))
* **storage:** make keyring cleanup best-effort and harden the library ([#39](https://github.com/mnavarrocarter/onvif-viewer/issues/39)) ([eb43048](https://github.com/mnavarrocarter/onvif-viewer/commit/eb4304869f5c3ab465f3c95b4ea25a943ed05c05))

## 0.1.0 (2026-12-05)


### Features

* add adaptive multi-camera monitoring grid ([#18](https://github.com/mnavarrocarter/onvif-viewer/issues/18)) ([e8fe979](https://github.com/mnavarrocarter/onvif-viewer/commit/e8fe9791ce9a84a61b566d504073484d3056241e))
* add keyboard pan and tilt controls ([#19](https://github.com/mnavarrocarter/onvif-viewer/issues/19)) ([7e24fda](https://github.com/mnavarrocarter/onvif-viewer/commit/7e24fda227f3da330affb4de6756cf0ec8bd4df4))
* add ONVIF camera viewing ([fe8847f](https://github.com/mnavarrocarter/onvif-viewer/commit/fe8847f6dbe355bc68fcc9c5d90a126749d79b74))
* add optional LAN web viewer ([#21](https://github.com/mnavarrocarter/onvif-viewer/issues/21)) ([e692a12](https://github.com/mnavarrocarter/onvif-viewer/commit/e692a124abdc1f3c349282c0decafb31171e01f0))
* bootstrap Rust libadwaita application ([b19b7fa](https://github.com/mnavarrocarter/onvif-viewer/commit/b19b7fa018ee42b7d4902e19eb1e992a673af8d7))
* capture ONVIF camera snapshots ([#15](https://github.com/mnavarrocarter/onvif-viewer/issues/15)) ([54b1ee9](https://github.com/mnavarrocarter/onvif-viewer/commit/54b1ee9e11570edb1a510bdffc74f4fbab56f54f)), closes [#3](https://github.com/mnavarrocarter/onvif-viewer/issues/3)
* persist camera configuration securely ([145fc12](https://github.com/mnavarrocarter/onvif-viewer/commit/145fc12e2d25bb67476ca21cfaf3ba3fd0446088))
* record camera clips and capture live snapshots ([#16](https://github.com/mnavarrocarter/onvif-viewer/issues/16)) ([d821676](https://github.com/mnavarrocarter/onvif-viewer/commit/d8216763083074ec556c4732487c224e89792e5d))
* show live camera device information ([#20](https://github.com/mnavarrocarter/onvif-viewer/issues/20)) ([b39365b](https://github.com/mnavarrocarter/onvif-viewer/commit/b39365b389410615f76505dd85bc638af063cd95))


### Bug Fixes

* bound RTSP buffering and report packet drops ([#13](https://github.com/mnavarrocarter/onvif-viewer/issues/13)) ([f369d9e](https://github.com/mnavarrocarter/onvif-viewer/commit/f369d9e3adbcda7531606363aaf4b080e54f2079))
* isolate one web viewer's pipeline error from other viewers ([#33](https://github.com/mnavarrocarter/onvif-viewer/issues/33)) ([d22943b](https://github.com/mnavarrocarter/onvif-viewer/commit/d22943b59ab06a156b7979972854973f37e5febb)), closes [#26](https://github.com/mnavarrocarter/onvif-viewer/issues/26)
* keep the grid visible when a library change fails ([#30](https://github.com/mnavarrocarter/onvif-viewer/issues/30)) ([90dff50](https://github.com/mnavarrocarter/onvif-viewer/commit/90dff5008d1810d72fd00a7f53059efd0aad1c37)), closes [#23](https://github.com/mnavarrocarter/onvif-viewer/issues/23)
* load cameras whose keyring secret is missing ([#29](https://github.com/mnavarrocarter/onvif-viewer/issues/29)) ([5ca4492](https://github.com/mnavarrocarter/onvif-viewer/commit/5ca449240ac252852e97c869f7925449deebee5a)), closes [#22](https://github.com/mnavarrocarter/onvif-viewer/issues/22)
* release the web sessions lock before PTZ camera calls ([#32](https://github.com/mnavarrocarter/onvif-viewer/issues/32)) ([13d9412](https://github.com/mnavarrocarter/onvif-viewer/commit/13d94126a87ae7816bef7619f8387ed72beb4211)), closes [#25](https://github.com/mnavarrocarter/onvif-viewer/issues/25)
* stop listed-but-silent camera tracks stalling recording and web viewing ([#34](https://github.com/mnavarrocarter/onvif-viewer/issues/34)) ([3869cde](https://github.com/mnavarrocarter/onvif-viewer/commit/3869cdeec45a5fdfbe9453d5309108e8e76334b5))
* stop the web transcoder flooding duplicate frames after idling ([#31](https://github.com/mnavarrocarter/onvif-viewer/issues/31)) ([bae8e92](https://github.com/mnavarrocarter/onvif-viewer/commit/bae8e922fea5202511daca228d208741090b5dc9))
