# Changelog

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
