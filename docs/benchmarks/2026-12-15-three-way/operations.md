# All measured operations

[Results](README.md) · [Interactive comparison](index.html) · [Method](method.md)

Each cell shows **median / p95 in milliseconds** unless a different unit is printed. Lower times are better. The main suite has 24 observations per cell. A dash means that the path has no corresponding operation. The [CSV](summary.csv) includes minima, quartiles, maxima, counts below 100 ms and per-call throughput.

## The original 15

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| List containers | 122.6 / 141.8 | 123.0 / 145.1 | 120.8 / 178.4 | 2.01 / 2.76 |
| List images | 123.1 / 142.0 | 123.7 / 137.8 | 124.6 / 178.0 | 2.51 / 3.64 |
| List networks | 129.5 / 149.7 | 121.8 / 138.5 | 121.4 / 145.5 | 2.63 / 3.30 |
| List volumes | 123.2 / 139.8 | 125.5 / 142.6 | 121.2 / 168.9 | 2.32 / 2.84 |
| Inspect Alpine image | 125.6 / 148.4 | 124.3 / 168.0 | 123.9 / 175.6 | 2.89 / 3.63 |
| Create, network off | 206.2 / 223.9 | 197.1 / 218.8 | 165.3 / 208.9 | 51.1 / 56.4 |
| Start, network off | 346.3 / 429.4 | 325.8 / 356.9 | 203.4 / 252.2 | 86.4 / 104.1 |
| Exec echo | 232.6 / 254.8 | 225.4 / 242.7 | 148.2 / 169.4 | 19.1 / 22.9 |
| Stop, network off | 237.3 / 286.7 | 319.4 / 336.1 | 199.5 / 248.2 | 77.6 / 95.8 |
| Remove stopped container | 137.4 / 153.4 | 138.7 / 193.6 | 134.0 / 191.5 | 13.6 / 17.1 |
| Run echo and remove, network off | 511.5 / 557.5 | 589.6 / 635.6 | 324.2 / 369.7 | 208.6 / 231.9 |
| Run true and remove, bridge | 747.4 / 846.6 | 788.1 / 861.3 | 509.6 / 577.0 | 403.3 / 447.8 |
| Exec true | 218.8 / 260.5 | 212.5 / 219.3 | 140.6 / 160.2 | 19.9 / 22.2 |
| Four execs into one container | 292.7 / 330.0 | 480.3 / 510.6 | 192.1 / 231.1 | 27.0 / 32.1 |
| Uncached build, three RUN steps | 2,064.8 / 2,300.6 | 2,042.5 / 2,272.8 | 1,673.6 / 1,737.2 | 1,251.9 / 1,358.8 |

## Nineteen additional cases

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Inspect selected runtime | 131.4 / 155.7 | 128.8 / 143.1 | 123.8 / 149.9 | 2.19 / 3.36 |
| Run echo and remove, bridge | 738.2 / 796.1 | 807.6 / 856.8 | 518.0 / 619.4 | 409.0 / 450.6 |
| Run true and remove, network off | 529.9 / 580.1 | 584.1 / 682.8 | 325.3 / 406.8 | 206.0 / 265.5 |
| Four runs, network off | 691.0 / 746.7 | 737.8 / 773.5 | 463.2 / 508.3 | 323.4 / 373.6 |
| List five services | 129.6 / 147.0 | 131.0 / 155.7 | 130.5 / 156.7 | 3.19 / 3.86 |
| Memory of five services | 2,192.4 / 2,226.1 | 2,159.2 / 2,212.6 | 2,154.6 / 2,176.6 | 12.0 / 16.5 |
| Pause | 158.3 / 196.0 | 149.7 / 178.9 | 141.7 / 178.1 | 15.2 / 17.0 |
| Unpause | 150.8 / 179.0 | 147.3 / 171.2 | 140.1 / 191.0 | 14.1 / 22.5 |
| Restart | 456.2 / 574.5 | 504.1 / 552.3 | 273.4 / 307.8 | 149.5 / 171.5 |
| Hash 192 MiB and write 1,024 files | 2,364.1 / 2,610.8 | 2,383.1 / 2,561.0 | 2,290.1 / 2,440.9 | 2,125.8 / 2,325.2 |
| Compose up, wait for three services | 2,013.6 / 2,158.8 | 1,962.1 / 2,146.8 | 1,475.5 / 1,613.3 | 1,302.4 / 1,343.3 |
| Compose exec, read shared file | 379.0 / 419.2 | 385.4 / 415.8 | 301.3 / 361.1 | 126.2 / 137.3 |
| Compose down with volumes | 963.9 / 1,057.4 | 1,036.0 / 1,112.9 | 893.4 / 926.5 | 717.5 / 772.8 |
| Exec, 4 MiB pipe round trip | 235.6 / 273.6 | 233.8 / 249.0 | 155.4 / 166.6 | 40.9 / 69.2 |
| Run, 4 MiB pipe round trip | 556.2 / 604.2 | 650.0 / 708.5 | 376.6 / 397.8 | 268.0 / 341.7 |
| Exec with TTY | 220.3 / 247.2 | 221.0 / 263.7 | 136.5 / 210.3 | 18.8 / 25.7 |
| Fresh 64 MiB image layer | 7,644.5 / 8,135.7 | 7,667.1 / 7,931.9 | 7,197.8 / 7,635.1 | 6,926.4 / 7,336.1 |
| Rebuild unchanged image | 713.0 / 798.2 | 691.5 / 767.4 | 669.6 / 781.6 | 164.9 / 177.1 |
| Rebuild after editing final input | 1,110.6 / 1,223.4 | 1,082.7 / 1,142.1 | 966.1 / 1,111.0 | 523.5 / 696.4 |

The resident client reads one memory snapshot. Docker also samples for CPU rate. The resident builds time tar creation and image loading through the Fast interface, while Docker uses Buildx. Compose uses the plugin across all paths.

## Nine network and volume cases

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Create Docker bridge | 165.1 / 183.1 | 169.6 / 209.4 | 161.8 / 204.2 | 40.0 / 48.3 |
| Connect running container | 231.2 / 245.3 | 239.7 / 284.8 | 216.3 / 231.4 | 83.9 / 97.0 |
| Disconnect running container | 253.2 / 305.6 | 268.3 / 308.5 | 231.7 / 270.8 | 125.2 / 146.4 |
| Create on named bridge | 197.5 / 240.5 | 211.4 / 258.3 | 170.3 / 184.9 | 46.5 / 58.2 |
| Remove Docker bridge | 226.3 / 251.6 | 231.5 / 255.1 | 222.5 / 240.5 | 75.6 / 108.3 |
| Run in existing container network | 479.1 / 505.3 | 561.7 / 636.5 | 291.9 / 342.5 | 164.5 / 182.4 |
| Create labeled volume | 133.9 / 150.1 | 136.6 / 172.5 | 132.1 / 146.0 | 5.88 / 6.99 |
| Create with volume, no copy | 203.2 / 257.6 | 200.4 / 229.0 | 172.5 / 186.8 | 46.4 / 73.6 |
| Create unnamed volume | 130.0 / 151.6 | 127.6 / 169.2 | 124.2 / 183.2 | 5.65 / 6.28 |

## Other command controls

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Wisp status, JSON | 52.3 / 76.0 | 52.5 / 67.5 | 53.5 / 63.3 | 54.5 / 64.2 |
| Start docker --version | 117.0 / 145.8 | 114.0 / 137.2 | 118.0 / 137.0 | — |
| Four runs, bridge | 1,163.9 / 1,229.8 | 1,176.7 / 1,228.9 | 953.8 / 1,014.8 | 822.4 / 887.1 |
| Run and fetch HTTP over bridge | 734.1 / 785.7 | 801.4 / 849.4 | 525.7 / 576.7 | 412.8 / 441.7 |
| Four runs with HTTP | 1,194.2 / 1,306.2 | 1,241.7 / 1,322.3 | 984.7 / 1,086.6 | 852.6 / 943.2 |
| HTTP control, echo only | 730.7 / 797.0 | 802.4 / 839.5 | 525.1 / 557.5 | 402.1 / 472.7 |
| HTTP control, true only | 736.2 / 835.2 | 800.9 / 835.5 | 523.4 / 557.0 | 400.0 / 469.3 |
| Create, bridge | 192.7 / 220.7 | 197.1 / 270.8 | 167.4 / 213.3 | 47.3 / 51.5 |
| Start, bridge | 431.7 / 483.0 | 426.3 / 484.8 | 278.1 / 341.5 | 151.5 / 165.5 |
| Stop, bridge | 381.7 / 432.8 | 443.7 / 502.7 | 320.5 / 340.8 | 195.8 / 225.3 |
| Remove, bridge | 138.4 / 163.1 | 138.4 / 169.9 | 133.9 / 156.4 | 13.1 / 17.3 |
| Exec 24 separate fsync writes | 355.4 / 374.6 | 352.9 / 383.7 | 261.4 / 276.6 | 134.5 / 158.7 |
| Exec, 4 MiB file round trip | 236.6 / 269.2 | 233.0 / 266.4 | 158.3 / 185.2 | 39.6 / 52.1 |
| Run, 4 MiB file round trip | 561.0 / 628.7 | 644.9 / 718.3 | 377.8 / 412.8 | 269.8 / 385.2 |
| Same build, network off | 1,390.0 / 1,657.9 | 1,393.1 / 1,462.7 | 1,083.9 / 1,164.5 | 574.3 / 674.4 |

## Throughput including container lifecycle

Rates are medians of individual rates. Higher is better. The 200 MB transfer uses decimal megabytes. Other transfers use mebibytes.

| Operation | Unit | Stock | Custom | Fast CLI | Fast resident |
| --- | --- | ---: | ---: | ---: | ---: |
| Read 16 MiB from stdout | MiB/s | 16.0 | 14.7 | 21.2 | 25.1 |
| Send 16 MiB to stdin | MiB/s | 17.9 | 17.1 | 24.1 | 29.6 |
| Read 200 MB from stdout | MB/s | 61.0 | 61.1 | 67.4 | 70.5 |
| Write 32 MiB to volume and sync | MiB/s | 40.7 | 38.0 | 57.3 | 74.2 |
| Read 32 MiB from volume | MiB/s | 43.2 | 40.4 | 60.6 | 77.3 |
| Write 32 MiB to Windows bind and sync | MiB/s | 28.1 | 26.9 | 35.1 | 41.3 |
| Read 32 MiB from Windows bind | MiB/s | 30.7 | 29.8 | 38.4 | 47.1 |

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Read 16 MiB from stdout | 997.8 / 1,087.1 | 1,084.9 / 1,124.4 | 753.5 / 865.9 | 636.5 / 694.2 |
| Send 16 MiB to stdin | 893.7 / 935.0 | 938.1 / 1,056.9 | 664.2 / 731.4 | 539.7 / 581.7 |
| Read 200 MB from stdout | 3,276.9 / 3,524.7 | 3,272.2 / 3,387.2 | 2,967.7 / 3,207.6 | 2,837.2 / 3,003.3 |
| Write 32 MiB to volume and sync | 787.1 / 873.9 | 842.8 / 911.2 | 558.8 / 631.6 | 431.1 / 477.2 |
| Read 32 MiB from volume | 740.6 / 811.1 | 793.0 / 842.9 | 528.0 / 589.9 | 414.2 / 457.7 |
| Write 32 MiB to Windows bind and sync | 1,137.1 / 1,187.9 | 1,187.8 / 1,257.5 | 912.9 / 1,063.9 | 774.2 / 858.4 |
| Read 32 MiB from Windows bind | 1,043.0 / 1,101.5 | 1,072.2 / 1,209.5 | 832.3 / 1,034.2 | 679.8 / 764.3 |

## Nested components

The hash and file timers are reported by the program inside the container. Packing is already included in the resident build time. Do not count these components again.

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| In guest, hash 192 MiB | 1,915.0 / 2,130.0 | 1,925.0 / 2,050.0 | 1,895.0 / 2,050.0 | 1,880.0 / 2,030.0 |
| In guest, write and hash 1,024 files | 190.0 / 230.0 | 190.0 / 220.0 | 190.0 / 220.0 | 190.0 / 230.0 |
| Uncached build, three RUN steps (tar only) | — | — | — | 1.45 / 3.32 |
| Same build, network off (tar only) | — | — | — | 1.31 / 1.67 |
| Fresh 64 MiB image layer (tar only) | — | — | — | 2.03 / 10.8 |
| Rebuild unchanged image (tar only) | — | — | — | 1.75 / 2.72 |
| Rebuild after editing final input (tar only) | — | — | — | 1.70 / 2.61 |

## Direct Docker API

The fourth column repeats the Fast API measurement in the guest with the resident client idle. All four columns use the same Python named-pipe measurement driver. Component times overlap their totals.

| Time in ms | Stock | Custom | Fast | Fast repeat |
| --- | ---: | ---: | ---: | ---: |
| List containers via API | 2.78 / 3.47 | 2.68 / 3.57 | 2.12 / 2.72 | 2.19 / 2.93 |
| Create via API | 70.3 / 78.4 | 73.1 / 84.3 | 46.9 / 49.8 | 47.6 / 61.5 |
| Start via API | 217.5 / 242.4 | 203.2 / 217.7 | 85.1 / 93.5 | 84.4 / 101.8 |
| Inspect via API | 3.36 / 3.81 | 3.37 / 3.85 | 2.80 / 3.27 | 2.74 / 4.50 |
| Exec echo with exit check | 101.0 / 109.6 | 96.8 / 104.4 | 22.3 / 26.0 | 23.2 / 28.7 |
| Exec phase, create | 2.96 / 3.97 | 3.06 / 3.85 | 2.35 / 3.12 | 2.56 / 3.53 |
| Exec phase, start and attach | 93.4 / 101.0 | 89.8 / 97.3 | 16.3 / 19.0 | 16.5 / 18.9 |
| Exec phase, confirm exit | 4.30 / 5.60 | 3.88 / 5.27 | 3.55 / 5.49 | 3.59 / 4.81 |
| Stop via API | 112.2 / 132.9 | 192.5 / 203.8 | 74.8 / 83.5 | 76.2 / 85.7 |
| Remove via API | 14.9 / 16.9 | 15.9 / 18.3 | 13.2 / 16.1 | 13.0 / 15.4 |
| One-shot true, network off | 382.5 / 409.4 | 467.8 / 481.9 | 204.9 / 217.8 | 207.6 / 230.0 |
| One-shot create, network off | 71.7 / 78.1 | 74.1 / 86.9 | 47.7 / 55.6 | 46.7 / 56.4 |
| One-shot start, network off | 216.7 / 233.8 | 200.2 / 214.1 | 83.2 / 90.3 | 84.6 / 90.7 |
| One-shot wait, network off | 70.3 / 81.2 | 173.6 / 180.4 | 60.4 / 68.7 | 62.3 / 71.8 |
| One-shot remove, network off | 18.8 / 23.9 | 15.0 / 19.7 | 13.2 / 14.4 | 13.3 / 16.8 |
| One-shot true, bridge | 616.0 / 636.2 | 688.3 / 779.1 | 402.1 / 435.9 | 404.3 / 467.5 |
| One-shot create, bridge | 72.2 / 84.4 | 73.8 / 88.8 | 47.4 / 56.2 | 48.1 / 62.0 |
| One-shot start, bridge | 308.1 / 337.9 | 297.7 / 342.5 | 154.4 / 180.7 | 153.7 / 176.9 |
| One-shot wait, bridge | 202.9 / 233.2 | 303.4 / 324.8 | 185.8 / 211.2 | 191.0 / 212.8 |
| One-shot remove, bridge | 16.8 / 23.9 | 15.8 / 20.1 | 13.5 / 14.7 | 13.2 / 15.2 |
| 1× exec, same container | 91.9 / 112.6 | 91.1 / 96.0 | 20.4 / 23.8 | 20.6 / 24.2 |
| 1× exec, separate containers | 91.5 / 101.9 | 90.9 / 99.6 | 19.7 / 26.6 | 20.6 / 23.0 |
| 2× exec, same container | 99.8 / 112.8 | 173.0 / 181.5 | 23.1 / 26.7 | 23.3 / 25.4 |
| 2× exec, separate containers | 100.3 / 111.6 | 102.1 / 109.5 | 22.9 / 26.7 | 23.4 / 26.7 |
| 4× exec, same container | 122.6 / 142.2 | 330.9 / 362.7 | 30.8 / 39.1 | 31.5 / 43.6 |
| 4× exec, separate containers | 119.1 / 132.3 | 126.6 / 143.3 | 30.7 / 37.6 | 31.3 / 36.2 |
| 8× exec, same container | 158.4 / 182.0 | 655.4 / 690.6 | 47.8 / 75.6 | 49.6 / 64.6 |
| 8× exec, separate containers | 155.4 / 192.4 | 170.9 / 215.3 | 47.9 / 59.4 | 50.7 / 60.1 |

## Fast-only experiments

Each case has 24 measured trials across two Fast resident profiles. The private-peer workload includes a Docker container control. These cases stay outside the main score.

| Case | n | Median ms | p95 ms | Max ms | Under 100 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cold import and run | 24 | 564.0 | 642.5 | 703.3 | 0 |
| Prepare after pruning | 24 | 537.0 | 598.8 | 613.3 | 0 |
| Prepared echo | 24 | 33.2 | 37.9 | 38.1 | 24 |
| Echo by tag | 24 | 32.5 | 41.0 | 42.2 | 24 |
| Four prepared echo jobs | 24 | 46.2 | 62.4 | 74.1 | 24 |
| Echo offline | 24 | 33.9 | 40.3 | 40.6 | 24 |
| True offline | 24 | 32.9 | 40.4 | 42.6 | 24 |
| Four jobs, private local peer each | 24 | 51.0 | 75.8 | 83.3 | 24 |
| Four jobs, private bridge each | 24 | 147.3 | 174.2 | 176.2 | 0 |
| Docker control, HTTP | 24 | 411.2 | 451.5 | 454.8 | 0 |
| Docker control, echo | 24 | 418.4 | 548.2 | 621.9 | 0 |
| Docker control, true | 24 | 425.2 | 455.1 | 475.1 | 0 |
| Private peer, HTTP | 24 | 37.6 | 48.2 | 50.7 | 24 |
| Private peer, HTTP by tag | 24 | 43.7 | 53.1 | 62.9 | 24 |
| Private peer, HTTP on demand | 24 | 42.2 | 48.4 | 48.4 | 24 |
| Private peer, echo | 24 | 33.4 | 41.7 | 43.4 | 24 |
| Private peer, echo on demand | 24 | 34.0 | 40.1 | 40.7 | 24 |
| Private peer, true | 24 | 31.6 | 38.2 | 40.2 | 24 |
| Private bridge, HTTP | 24 | 89.9 | 115.1 | 115.5 | 19 |
| Private bridge, HTTP by tag | 24 | 87.8 | 129.9 | 234.9 | 17 |
| Private bridge, HTTP on demand | 24 | 93.6 | 125.7 | 125.9 | 14 |
| Private bridge, echo | 24 | 83.2 | 111.9 | 120.2 | 21 |
| Private bridge, echo on demand | 24 | 80.7 | 117.6 | 120.1 | 17 |
| Private bridge, true | 24 | 75.8 | 111.4 | 157.2 | 20 |
| Verify saved Alpine and prepare | 24 | 85.6 | 95.0 | 96.8 | 24 |
| First prepared job after restart | 24 | 51.5 | 73.8 | 74.6 | 24 |

## Follow-up on nine slower Fast CLI p95s

We selected these cases after the Fast CLI p95 exceeded stock by more than 5% in the main comparison. Each case has 100 measured calls in one fresh profile per path, stock first. These results leave the main scores unchanged.

| Time in ms | Stock | Fast CLI |
| --- | ---: | ---: |
| List containers | 120.0 / 144.4 | 118.7 / 134.7 |
| List images | 117.8 / 146.8 | 119.5 / 141.8 |
| List volumes | 118.6 / 147.2 | 118.9 / 133.0 |
| Inspect Alpine image | 120.9 / 152.8 | 121.9 / 152.1 |
| Remove stopped container | 134.4 / 149.9 | 132.6 / 145.0 |
| List five services | 120.9 / 135.1 | 118.0 / 128.5 |
| Unpause | 139.8 / 154.6 | 128.5 / 148.1 |
| Create Docker bridge | 167.4 / 193.2 | 164.5 / 192.8 |
| Create unnamed volume | 127.5 / 146.4 | 123.3 / 141.8 |

## Whole workflows

Twenty measured runs on two ready profiles per path. The whole PowerShell sequence includes setting up arguments and checking each reply. A session creates, starts, inspects, performs three execs, stops, inspects the exit and removes the container.

| Time in ms | Stock | Custom | Fast CLI | Fast resident |
| --- | ---: | ---: | ---: | ---: |
| Inventory, five sequential Docker commands | 599.6 / 645.3 | 597.0 / 662.4 | 614.1 / 654.6 | 8.73 / 9.98 |
| Container session, network off | 1,859.5 / 1,923.4 | 1,885.3 / 1,996.9 | 1,397.9 / 1,465.4 | 298.0 / 330.4 |
| Container session, default bridge | 2,055.5 / 2,203.0 | 2,091.7 / 2,241.5 | 1,617.1 / 1,733.7 | 484.0 / 518.3 |

## Comparison with previous Fast measurements

The [historical check](repeatability.csv) compares the new resident measurements with the earlier December 15 results. These older calls are outside the rerun scores. The earlier saved-task check has no equivalent on the two older engines and is tracked under Fast-only experiments.
