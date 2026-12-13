# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# STDOUT: 0 True [(60, 776746383, False), (20000, 786246697, True), (20051, 436836921, False), (1, 1000000006, True), (20103, 732821488, False), (1, 1000000006, True), (1, 1000000006, True), (60, 776746383, False)] []
# STDOUT: 1 True [(4096, 157744727, False), (127, 827950935, False), (4096, 157744727, False)] []
# STDOUT: 2 True [(20000, 304476606, False), (129, 618475213, False), (141, 725541194, True), (20000, 383018330, False), (0, 0, False), (1, 1000000006, True), (1, 1000000006, True), (20000, 304476606, False)] []
# STDOUT: 3 True [(1027, 42245063, True), (1001, 630675306, True), (1001, 630675306, True), (1044, 144858777, True), (1027, 42245063, True)] [(1001, 630675306, True), (1001, 630675306, True)]
# STDOUT: 4 True [(34, 940303430, True), (19999, 134469738, True), (29, 530237959, True), (111, 41780358, False), (34, 940303430, True)] [(19999, 134469738, True), (19999, 134469738, True)]
# STDOUT: 5 True [(58, 25154055, False), (90, 830534386, False), (97, 308400666, False), (58, 25154055, False), (97, 716753396, True), (58, 25154055, False)] []
# STDOUT: 6 True [(128, 288460003, False), (128, 968083310, False), (128, 968083310, False), (0, 0, False), (128, 288460003, False)] [(128, 968083310, False), (128, 968083310, False)]
# STDOUT: 7 True [(58, 107245428, True), (20000, 137313846, False), (20001, 274627692, False), (20001, 274627692, False), (20001, 274627692, False), (20047, 862601277, False), (20001, 274627692, False), (20035, 837368805, False), (20001, 684693163, False)] []
# STDOUT: 8 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (198, 828611213, False), (0, 0, False)] []
# STDOUT: 9 True [(284, 898481262, True), (20000, 84290786, False), (20000, 549523159, False), (20001, 831418434, True), (20000, 380941587, True), (20001, 792146735, False), (20001, 703349206, False), (0, 0, False), (20009, 57395476, False)] []
# STDOUT: 10 True [(198, 728964120, False), (198, 873703251, True), (253, 336635623, False), (251, 834158911, False), (197, 107122494, False), (220, 102970001, False), (251, 344344605, True), (198, 728964120, False)] []
# STDOUT: 11 True [(232, 465310754, False), (0, 0, False), (0, 0, False), (0, 0, False)] [(0, 0, False), (0, 0, False)]
# STDOUT: 12 True [(1000, 831694268, False), (1000, 509642167, False), (1040, 973819189, False), (1000, 831694268, False), (1000, 831694268, False)] []
# STDOUT: 13 True [(4, 999999994, True), (4134, 994857027, False), (4099, 480785861, False), (4134, 914026973, False), (4135, 347268078, False), (4145, 927227607, False), (4145, 927227600, False), (4134, 85973026, True), (4097, 493595289, False), (4146, 4855124, False)] [(4134, 914026973, False), (4134, 914026973, False)]
# STDOUT: 14 True [(20020, 803514027, True), (4089, 336290984, False), (20000, 211756747, False), (4127, 985464790, False), (20000, 709659650, True), (20020, 803514027, True)] []
# STDOUT: 15 True [(8, 239, False), (9, 259, False), (32, 172649458, False), (65, 235870016, False), (33, 345298916, False), (33, 410065727, True), (73, 827097022, False), (65, 129003871, False), (33, 345298917, False), (8, 239, False)] []
# STDOUT: 16 True [(1, 1000000006, True), (20000, 73304651, True), (20000, 73304651, True), (20001, 614428880, False), (82, 993282280, False), (0, 0, False), (20030, 855655630, False), (1, 1000000006, True)] []
# STDOUT: 17 True [(16, 999967239, True), (128, 723336697, False), (128, 669306045, False), (1, 1000000006, True), (128, 530520445, True), (106, 638582425, True), (16, 999967239, True)] [(128, 669306045, False), (128, 669306045, False)]
# STDOUT: 18 True [(89, 766848750, True), (128, 571490204, True), (10, 999999238, True), (128, 428509289, False), (35, 196641974, True), (128, 948002526, True), (128, 178200463, True), (128, 821799799, False), (129, 857018578, False)] [(128, 145928322, True), (128, 571490204, True)]
# STDOUT: 19 True [(198, 298048630, False), (200, 838484634, False), (126, 936361592, False), (126, 936361592, False), (201, 676969261, False), (0, 0, False), (0, 0, False), (128, 997713665, False), (201, 834650829, True)] []
# STDOUT: 20 True [(4108, 974987710, True), (4108, 418590368, True), (4108, 974987710, True)] []
# STDOUT: 21 True [(1018, 794400765, False), (1019, 977752556, False), (1019, 387818020, False), (1019, 387818256, False), (1067, 244419978, False), (1067, 856601729, False), (1014, 842112248, False), (1019, 819864798, False)] []
# STDOUT: 22 True [(91, 265253507, False), (91, 265253508, False), (91, 265253507, False), (91, 289388405, False), (92, 530507015, False), (91, 265253507, False)] []
# STDOUT: 23 True [(4157, 597956815, False), (4096, 818051241, False), (4094, 5393415, False), (4157, 442960783, False), (3, 6, False), (4094, 46641542, False), (4157, 603680766, True), (4097, 722365732, True)] []
# STDOUT: 24 True [(1001, 366093050, False), (4097, 328615028, False), (0, 0, False), (4097, 564430465, True), (4097, 269353266, False), (51, 833783734, False), (4098, 235815437, True), (4098, 556482382, True), (1001, 366093050, False)] [(51, 833783734, False), (51, 833783734, False)]
# STDOUT: 25 True [(63, 102989529, False), (1058, 185155686, True), (1000, 792171238, True), (103, 6270330, False), (1, 1000000006, True), (63, 102989529, False)] []
# STDOUT: 26 True [(19999, 424306068, False), (20001, 977048894, False), (20001, 553004545, False), (20001, 533290211, True), (4, 999999993, True), (20000, 511475572, True), (20001, 977048895, False)] []
# STDOUT: 27 True [(19999, 69018783, False), (62, 329524421, False), (0, 0, False), (1, 1, False), (19999, 69018783, False)] []
# STDOUT: 28 True [(32, 779091465, True), (200, 278536530, False), (201, 814665952, False), (12, 3072, False), (61, 150437792, False), (201, 500554935, True), (201, 95425273, True), (200, 594870345, True), (12, 3065, False), (32, 779091465, True)] [(200, 278536530, False), (200, 278536530, False)]
# STDOUT: 29 True [(20006, 699503133, True), (0, 0, False), (20000, 89236264, True), (20000, 89236264, True), (20000, 320829207, False), (65, 533691743, False), (20000, 89054737, True), (20006, 699503133, True)] []
# STDOUT: 30 True [(0, 0, False), (4097, 730340048, True), (1, 1000000006, True), (0, 0, False)] []
# STDOUT: 31 True [(41, 800387943, True), (94, 399237038, True), (33, 158608315, False), (36, 731133486, True), (41, 800387943, True)] [(41, 800387943, True), (41, 800387943, True)]
# STDOUT: 32 True [(2, 1000000005, True), (2, 3, False), (3, 6, False), (0, 0, False), (0, 0, False), (0, 0, False), (2, 1000000005, True)] []
# STDOUT: 33 True [(54, 483778449, False), (20000, 682991667, True), (20000, 289541693, True), (20000, 228269940, False), (1000, 269985937, True), (54, 483778449, False)] []
# STDOUT: 34 True [(4097, 879876171, False), (1, 1000000006, True), (1, 1000000006, True), (9, 999999751, True), (0, 0, False), (4097, 879876171, False)] []
# STDOUT: 35 True [(63, 486827703, True), (20000, 101256576, False), (0, 0, False), (20000, 898743430, True), (98, 283501988, True), (1, 1000000006, True), (20000, 691191113, False), (58, 471275342, False), (20000, 332968990, False), (63, 486827703, True)] []
# STDOUT: 36 True [(1052, 450740677, False), (186, 315758001, False), (1000, 904927816, False), (1054, 773077419, False)] []
# STDOUT: 37 True [(199, 295952216, False), (19999, 589601510, True), (199, 295952216, False), (199, 295952216, False), (200, 591904432, False), (0, 0, False), (0, 0, False), (199, 295952216, False)] []
# STDOUT: 38 True [(0, 0, False), (0, 0, False), (0, 0, False)] [(0, 0, False), (0, 0, False)]
# STDOUT: 39 True [(200, 842505436, False), (232, 697520912, False), (200, 842505436, False)] [(232, 697520912, False), (232, 697520912, False)]
# STDOUT: 40 True [(55, 787979581, True), (64, 905907670, False), (1000, 369074915, False), (55, 787979581, True)] []
# STDOUT: 41 True [(227, 153038416, False), (999, 411805512, False), (199, 618938278, True), (227, 153038416, False)] []
# STDOUT: 42 True [(153, 45347570, False), (128, 991203376, False), (153, 45347570, False)] []
# STDOUT: 43 True [(129, 271281051, True), (65, 328291827, False), (65, 328291827, False), (0, 0, False), (7, 71, False), (113, 565790743, False), (113, 762501093, True), (129, 271281051, True)] []
# STDOUT: 44 True [(20005, 561812685, True), (20005, 982784254, True), (19998, 428075137, False), (3, 1000000000, True), (20000, 468212011, True), (1, 1000000006, True), (20000, 531787982, False), (19998, 428075137, False), (20005, 982784261, True), (20005, 561812685, True)] []
# STDOUT: 45 True [(0, 0, False), (0, 0, False), (1, 1000000006, True), (1000, 990674772, True), (2, 1000000005, True), (57, 533524785, False), (0, 0, False)] [(57, 533524785, False), (57, 533524785, False)]
# STDOUT: 46 True [(1, 1000000006, True), (103, 905485119, False), (1, 1000000006, True), (4096, 598076437, True), (4097, 162966201, False), (64, 628494547, True), (4097, 573031672, False), (1, 1000000006, True)] []
# STDOUT: 47 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 48 True [(0, 0, False), (0, 0, False), (41, 488379923, True), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 49 True [(152, 375774708, True), (1001, 400235524, True), (19994, 663490480, False), (128, 281497573, True), (1000, 537313965, True), (20036, 858388158, False), (126, 994608236, True), (128, 702473459, False), (1001, 183956942, False), (152, 375774708, True)] []
# STDOUT: 50 True [(2050, 522643526, True), (4097, 496932245, True), (4097, 496932245, True), (4139, 389629073, False), (4097, 443555601, False)] []
# STDOUT: 51 True [(20003, 629534496, True), (20008, 707540049, True), (20009, 807960128, True), (20000, 78691812, True), (20008, 739293618, False), (20008, 685811782, True), (20017, 837791326, True), (20008, 318285273, True), (20003, 629534496, True)] []
# STDOUT: 52 True [(92, 657997343, True), (64, 80500453, True), (64, 80500453, True), (64, 80500453, True), (126, 29420733, True), (92, 657997343, True)] []
# STDOUT: 53 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (62, 609189505, False), (0, 0, False)] [(62, 609189505, False), (62, 609189505, False)]
# STDOUT: 54 True [(4, 999999999, True), (128, 746434940, True), (128, 746434941, True), (0, 0, False), (128, 253565063, False), (27, 67108864, False), (3, 1000000000, True), (128, 746434940, True), (4, 999999999, True)] [(27, 67108864, False), (27, 67108864, False)]
# STDOUT: 55 True [(4120, 431796912, True), (4120, 965888765, True), (4097, 211482291, False), (4098, 577035424, True), (4120, 822628957, False), (4120, 574236517, True), (4097, 933159280, True), (4120, 144879362, False), (4120, 496435679, True)] []
# STDOUT: 56 True [(64, 33576411, True), (0, 0, False), (0, 0, False), (64, 33576412, True), (64, 588377959, False), (0, 0, False), (126, 153724679, False), (64, 33576411, True)] []
# STDOUT: 57 True [(58, 789195255, False), (59, 371090166, True), (58, 789195255, False), (58, 160285414, True), (170, 265740127, False), (58, 789195255, False)] [(58, 160285414, True), (58, 160285414, True)]
# STDOUT: 58 True [(0, 0, False), (0, 0, False), (34, 410065471, True), (34, 410065471, True), (34, 410065471, True), (33, 589934535, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 59 True [(0, 0, False), (42, 23240159, False), (0, 0, False)] []
# STDOUT: 60 True [(4147, 3633663, False), (4097, 49685964, False), (4097, 506794504, False), (4147, 3633663, False), (4098, 43512663, False), (0, 0, False), (4143, 192875659, False), (4097, 49685964, False), (4147, 3633663, False)] [(4147, 3633663, False), (4147, 3633663, False)]
# STDOUT: 61 True [(4102, 721641001, False), (4096, 223099360, True), (4102, 721641001, False)] []
# STDOUT: 62 True [(49, 25259669, True), (4097, 1595359, True), (1, 1000000006, True), (4114, 107024457, True), (49, 25259669, True)] [(4114, 107024457, True), (4114, 107024457, True)]
# STDOUT: 63 True [(1061, 617929319, True), (999, 629851769, True), (1061, 259454338, True), (1061, 889306107, True), (1061, 474019152, True), (1061, 617929319, True)] []
# STDOUT: 64 True [(1000, 640554440, False), (1000, 359445566, True), (1000, 640554441, False), (1000, 640554441, False), (1000, 640554440, False)] []
# STDOUT: 65 True [(20000, 859626397, False), (63, 706819900, False), (63, 293180106, True), (0, 0, False), (60, 990898647, False), (0, 0, False), (0, 0, False), (63, 706819900, False), (20000, 859626397, False)] []
# STDOUT: 66 True [(1001, 605809881, False), (1000, 421163244, False), (0, 0, False), (1001, 842326488, False)] []
# STDOUT: 67 True [(0, 0, False), (0, 0, False), (4095, 944363607, False), (0, 0, False), (4095, 55636399, True), (1, 1000000006, True), (0, 0, False), (4096, 888727207, False), (4095, 944363606, False), (0, 0, False)] []
# STDOUT: 68 True [(4547, 375927463, True), (0, 0, False), (4529, 967741807, False), (4529, 967741807, False), (0, 0, False), (4547, 706478399, False), (4529, 967741807, False), (0, 0, False), (4547, 293521601, True)] []
# STDOUT: 69 True [(63, 778833973, True), (3, 1000000000, True), (63, 221166027, False), (63, 778833973, True)] [(200, 868213574, False), (63, 221166027, False)]
# STDOUT: 70 True [(127, 207047510, False), (0, 0, False), (127, 792952496, True), (127, 792952496, True), (0, 0, False), (18, 999868935, True), (127, 207047511, False), (127, 207047511, False), (127, 207047510, False)] []
# STDOUT: 71 True [(90, 814926146, False), (0, 0, False), (0, 0, False), (89, 239129470, False), (122, 940880803, False), (89, 925359834, False), (89, 239129725, False), (87, 727208057, False), (122, 331911147, True), (90, 478258940, False)] []
# STDOUT: 72 True [(996, 212568448, False), (128, 341184672, False), (996, 514981921, False)] [(996, 173797249, False), (996, 514981921, False)]
# STDOUT: 73 True [(0, 0, False), (4097, 788378021, True), (105, 135297657, False), (0, 0, False), (4097, 185953229, True), (4097, 949344539, False), (116, 112477755, True), (0, 0, False)] []
# STDOUT: 74 True [(4159, 920287746, True), (63, 949017185, True), (4097, 303892700, True), (64, 725676616, True), (4159, 920287746, True)] []
# STDOUT: 75 True [(999, 822864294, True), (1000, 22907574, False), (1000, 511287497, False)] []
# STDOUT: 76 True [(108, 168095451, True), (66, 825280563, False), (65, 912640286, False), (65, 87359721, True), (108, 168095451, True)] []
# STDOUT: 77 True [(4097, 57310161, True), (4097, 242395468, True), (4097, 57310161, True), (4097, 525507768, True), (4156, 803439695, True), (4097, 57310161, True)] []
# STDOUT: 78 True [(4129, 452458439, False), (4096, 265587205, False), (4129, 452458439, False)] []
# STDOUT: 79 True [(125, 40903359, True), (0, 0, False), (0, 0, False), (125, 959096647, False), (125, 40903359, True), (125, 959096646, False), (0, 0, False), (125, 40903359, True)] []
# STDOUT: 80 True [(239, 386741549, True), (238, 71532660, False), (237, 98727180, False), (238, 865506497, True), (237, 807625503, False), (238, 555008836, False), (301, 824221897, True), (239, 892701016, True)] []
# STDOUT: 81 True [(20005, 448078741, False), (19999, 248122740, False), (19999, 960126237, False), (20005, 448078741, False)] []
# STDOUT: 82 True [(0, 0, False), (0, 0, False), (1, 1, False), (0, 0, False), (3, 1000000003, True), (0, 0, False), (0, 0, False)] []
# STDOUT: 83 True [(129, 635411954, False), (128, 317705977, False), (128, 317705977, False), (135, 666364776, False), (128, 317705977, False), (148, 860206786, False), (135, 333635103, True), (164, 511532678, False), (129, 635411954, False)] []
# STDOUT: 84 True [(20000, 353852705, False), (0, 0, False), (0, 0, False), (65, 181066222, False), (20000, 353852708, False), (102, 609959582, False), (0, 0, False), (56, 250868896, False), (63, 290314134, False), (20000, 353852705, False)] []
# STDOUT: 85 True [(1058, 561569328, False), (1000, 986128215, False), (1015, 449122929, False), (0, 0, False), (1024, 917383613, False), (1058, 561569328, False)] [(0, 0, False), (0, 0, False)]
# STDOUT: 86 True [(0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 87 True [(62, 637134053, False), (64, 222151484, False), (64, 222151485, False), (64, 152905235, False), (64, 991612380, True), (65, 301902319, True), (65, 626954670, True), (65, 230539105, False), (64, 505935015, False), (63, 111075742, False)] []
# STDOUT: 88 True [(19997, 531288948, False), (20010, 319023360, False), (19997, 890345630, True), (19997, 531288948, False)] []
# STDOUT: 89 True [(64, 253099219, False), (64, 283583636, True), (0, 0, False), (0, 0, False), (64, 283583636, True), (65, 567167272, True), (64, 253099219, False)] [(0, 0, False), (0, 0, False)]
# STDOUT: 90 True [(1, 1000000006, True), (0, 0, False), (1000, 9995004, False), (1000, 9995004, False), (1, 1000000006, True)] []
# STDOUT: 91 True [(0, 0, False), (4119, 618160324, False), (30, 805306368, False), (4119, 886595780, False), (0, 0, False)] [(0, 0, False), (0, 0, False)]
# STDOUT: 92 True [(80, 248320570, False), (34, 589934536, False), (70, 635008130, False), (70, 635008130, False), (61, 329782196, False), (196, 70470794, False), (63, 758556784, True), (80, 248320570, False)] []
# STDOUT: 93 True [(127, 374461573, False), (41, 511620083, False), (127, 249386744, False), (127, 124133521, False), (127, 761006828, False), (127, 635753604, False), (127, 249386744, False), (41, 488379922, True), (126, 852842916, False), (127, 374461573, False)] [(127, 374461573, False), (127, 374461573, False)]
# STDOUT: 94 True [(41, 488379923, True), (20000, 236174778, True), (20001, 866634025, False), (20026, 709252659, True), (20000, 897191214, True), (20026, 539760872, True), (20026, 197632576, True), (41, 488379923, True)] []
# STDOUT: 95 True [(66, 786143666, True), (4097, 64647298, False), (4097, 363307212, True), (4097, 492601809, False), (4151, 203603905, True), (4097, 64647298, False), (4097, 363307213, True), (66, 786143666, True)] []
# STDOUT: 96 True [(1056, 338471541, True), (127, 796515464, False), (999, 610159540, False), (1056, 230904510, False), (127, 796515464, False), (1056, 362126411, True), (998, 12453439, False), (47, 731560131, False), (1056, 230904507, False), (1056, 338471541, True)] []
# STDOUT: 97 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (1, 1000000006, True), (47, 256314919, True), (3, 1000000000, True), (47, 256314919, True), (0, 0, False)] []
# STDOUT: 98 True [(198, 14554161, False), (198, 14554161, False), (0, 0, False), (198, 14554161, False), (198, 14554161, False)] []
# STDOUT: 99 True [(236, 165231560, False), (236, 468927777, False), (200, 542191403, False), (236, 165231560, False)] []
# STDOUT: 100 True [(1, 1000000006, True), (4098, 987190600, False), (4098, 524429489, True), (4098, 12809406, True), (1, 1000000006, True), (1, 1000000006, True)] []
# STDOUT: 101 True [(5, 23, False), (0, 0, False), (0, 0, False), (2, 3, False), (2, 2, False), (5, 23, False)] []
# STDOUT: 102 True [(0, 0, False), (19999, 191416216, False), (20027, 868074210, False), (20027, 349571645, False), (20000, 382832432, False), (19997, 648700488, False), (0, 0, False)] []
# STDOUT: 103 True [(71, 27311201, True), (32, 102681512, True), (33, 205363024, True), (71, 845293016, False), (71, 360070018, True), (33, 767617861, True), (33, 205363023, True), (71, 360070018, True), (71, 27311201, True)] [(32, 102681512, True), (32, 102681512, True)]
# STDOUT: 104 True [(20002, 557636248, False), (20000, 519212085, False), (20001, 38424163, False), (20001, 479231107, False), (20002, 557636248, False)] []
# STDOUT: 105 True [(45, 185921272, False), (64, 183617422, False), (1, 1, False), (52, 568227248, True), (200, 102557373, False), (7, 64, False), (263, 612352647, False), (45, 185921272, False)] []
# STDOUT: 106 True [(1, 1, False), (1, 1, False), (0, 0, False), (1, 1, False)] []
# STDOUT: 107 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 108 True [(19999, 871356118, True), (64, 735639975, False), (19999, 496921555, True), (64, 752739955, True), (19999, 687891229, True), (19999, 871356118, True)] [(19999, 871356118, True), (19999, 871356118, True)]
# STDOUT: 109 True [(0, 0, False), (0, 0, False), (0, 0, False), (997, 740240147, True), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (997, 740240147, True), (0, 0, False)] []
# STDOUT: 110 True [(20048, 695586588, False), (20000, 235471134, False), (4097, 952064103, False), (20050, 550963260, False)] []
# STDOUT: 111 True [(66, 527429093, False), (63, 83667785, False), (47, 256314919, True), (64, 167335568, False), (101, 451620834, False), (63, 916332222, True), (64, 167335568, False)] [(66, 248355793, False), (64, 167335568, False)]
# STDOUT: 112 True [(20000, 482908802, True), (19999, 758545605, False), (131, 630356467, False), (20000, 482908802, True)] []
# STDOUT: 113 True [(102, 651221635, True), (64, 982567003, True), (64, 982567003, True), (64, 422052632, True), (102, 277253550, True), (61, 10959192, True), (62, 359428812, False), (122, 910502576, True), (98, 814911575, True), (102, 651221635, True)] []
# STDOUT: 114 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 115 True [(4158, 29871241, False), (4158, 772024480, False), (0, 0, False), (4158, 610249626, False)] []
# STDOUT: 116 True [(0, 0, False), (0, 0, False), (20062, 809618872, False), (0, 0, False), (19999, 846342262, False), (0, 0, False), (0, 0, False), (19999, 846342262, False), (0, 0, False)] []
# STDOUT: 117 True [(190, 59516049, False), (1000, 142032782, False), (190, 59516049, False)] []
# STDOUT: 118 True [(3, 1000000000, True), (0, 0, False), (3, 1000000000, True)] []
# STDOUT: 119 True [(64, 559105330, True), (1, 1000000006, True), (1000, 760185114, True), (64, 559105330, True)] []
# STDOUT: 120 True [(120, 884580376, False), (120, 884580375, False), (199, 795729209, False), (0, 0, False), (199, 559783847, False), (199, 469505483, False), (199, 976666758, False), (120, 884580376, False)] [(0, 0, False), (0, 0, False)]
# STDOUT: 121 True [(31, 49572618, True), (4097, 543167920, False), (4097, 456832086, True), (31, 49572618, True)] [(4097, 456832086, True), (4097, 456832086, True)]
# STDOUT: 122 True [(199, 855464260, True), (199, 444944667, False), (199, 555055340, True), (209, 623335823, False), (209, 178391159, False), (3, 1000000000, True), (0, 0, False), (227, 828080315, True), (199, 555055340, True), (199, 855464260, True)] []
# STDOUT: 123 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 124 True [(64, 449669558, False), (64, 13383896, False), (64, 13383896, False), (92, 200667592, False), (62, 286970870, True), (64, 449669558, False)] [(62, 286970870, True), (62, 286970870, True)]
# STDOUT: 125 True [(201, 599054657, True), (40, 488379925, True), (0, 0, False), (200, 200472674, False), (0, 0, False), (0, 0, False), (200, 799527588, True), (201, 599054657, True)] []
# STDOUT: 126 True [(0, 0, False), (64, 507297549, False), (4096, 41078468, True), (52, 409924031, False), (64, 355739535, False), (0, 0, False)] []
# STDOUT: 127 True [(995, 221733584, True), (0, 0, False), (995, 778266423, False), (995, 843246409, False), (200, 935019766, False), (995, 843246409, False), (995, 221733584, True)] []
# STDOUT: 128 True [(1138, 566209552, True), (20000, 691797511, False), (20043, 155607444, False)] []
# STDOUT: 129 True [(19999, 576946128, False), (19996, 650681677, False), (19999, 576946128, False)] []
# STDOUT: 130 True [(4106, 614656411, False), (0, 0, False), (0, 0, False), (4097, 601953662, True), (4097, 332905375, True), (4106, 447550810, True)] [(0, 0, False), (0, 0, False)]
# STDOUT: 131 True [(20067, 55266538, False), (20049, 827571536, False), (20011, 190720496, False), (20049, 363148970, True), (20068, 822429173, False), (0, 0, False), (0, 0, False), (20068, 932623889, False), (20068, 932623892, False)] []
# STDOUT: 132 True [(62, 852656621, True), (66, 519060649, False), (67, 329376018, False), (67, 565624274, False), (31, 748769294, True), (69, 152485164, False), (67, 375939643, False)] []
# STDOUT: 133 True [(65, 891448953, True), (64, 445724477, True), (29, 645628785, True), (101, 84802445, False), (65, 891448953, True)] []
# STDOUT: 134 True [(0, 0, False), (0, 0, False), (4097, 350278809, True), (128, 692517932, True), (4097, 649721198, False), (185, 385232548, True), (4097, 629142160, True), (0, 0, False)] []
# STDOUT: 135 True [(55, 616618809, True), (1, 1000000006, True), (2, 1000000005, True), (128, 951366957, True), (125, 494802141, False), (46, 628157463, True), (128, 958417107, False), (25, 983222791, True), (55, 616618809, True)] []
# STDOUT: 136 True [(998, 381406023, True), (0, 0, False), (20001, 991669799, False), (20063, 329940918, False), (0, 0, False), (20000, 995834903, False)] []
# STDOUT: 137 True [(0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 138 True [(118, 907421760, True), (0, 0, False), (118, 907421760, True)] []
# STDOUT: 139 True [(0, 0, False), (3, 4, False), (4, 8, False), (0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 140 True [(62, 791029445, False), (62, 524587075, False), (62, 791029445, False)] []
# STDOUT: 141 True [(0, 0, False), (4097, 474125175, True), (4097, 580629411, True), (1001, 295085844, False), (4097, 788276477, True), (1002, 442628766, False), (4097, 326582253, True), (0, 0, False)] []
# STDOUT: 142 True [(4100, 127421061, False), (4146, 299510374, False), (4146, 931183772, False), (4157, 397241661, False), (4146, 68816490, True), (4146, 68816493, True), (36, 870458283, True), (4097, 359072628, True), (4168, 277252501, True), (4100, 127421061, False)] []
# STDOUT: 143 True [(20000, 851552068, True), (4092, 585285875, True), (20000, 851552068, True), (4143, 44908133, True), (4143, 341504587, False), (4164, 22622915, False), (20000, 851552068, True)] []
# STDOUT: 144 True [(2, 3, False), (0, 0, False), (0, 0, False), (2, 3, False)] []
# STDOUT: 145 True [(0, 0, False), (0, 0, False), (0, 0, False), (0, 0, False)] []
# STDOUT: 146 True [(4125, 938619554, False), (4093, 993727226, False), (4094, 987454445, False), (2, 3, False), (4094, 400032329, False), (4094, 149559735, True), (4125, 938619554, False)] []
# STDOUT: 147 True [(999, 188785327, False), (128, 393082494, False), (997, 686851086, False), (128, 905615636, True), (128, 905615636, True), (0, 0, False), (999, 115775238, False), (997, 686851086, False), (999, 2093729, False), (999, 188785327, False)] []
# STDOUT: 148 True [(128, 533356292, True), (185, 64110004, True), (100, 976142642, False), (0, 0, False), (128, 533356292, True)] []
# STDOUT: 149 True [(200, 500815739, False), (200, 499183885, True), (200, 500816123, False), (9, 999999620, True), (211, 328589326, True), (1, 1000000006, True), (211, 798954155, True), (211, 798954156, True), (33, 410065858, True), (200, 500816123, False)] []
# Random chains of exact-int &, |, ^, +, -, ~ and constant << over operands of random signs
# and widths (0 to 20000 bits), run hot so fused big-int regions (jit-ir.md §2.1) take
# them; the digests are CPython's. Some programs keep intermediates in a list or rebind an
# operand to a result, so a region's outputs feed the next iteration.

import random

rng = random.Random(20261213)
OPS = ["&", "|", "^", "+", "-"]


def operand(names):
    r = rng.random()
    if r < 0.12:
        return str(rng.choice([0, 1, -1, 3, 255, -7, 1 << 40, -(1 << 33)]))
    if r < 0.2:
        return "~" + rng.choice(names)
    return rng.choice(names)


def program(index):
    names = ["a", "b", "c", "d"][: rng.randint(1, 4)]
    temps = []
    lines = []
    for t in range(rng.randint(2, 9)):
        pool = names + temps
        if rng.random() < 0.2:
            expr = "(%s << %d)" % (operand(pool), rng.randint(1, 63))
        else:
            expr = "(%s %s %s)" % (operand(pool), rng.choice(OPS), operand(pool))
            if rng.random() < 0.4:
                expr = "(%s %s %s)" % (expr, rng.choice(OPS), operand(pool))
        name = "t%d" % t
        lines.append("%s = %s" % (name, expr))
        temps.append(name)
    keep = rng.random() < 0.3
    carried = rng.random() < 0.5
    body = ["        " + line for line in lines]
    if keep:
        body.append("        kept.append(%s)" % rng.choice(temps))
    if carried:
        # Feed results back, masked so widths stay bounded.
        body.append("        %s = %s & mask" % (names[0], temps[-1]))
    body.append("        acc ^= %s" % temps[-1])
    src = "def f%d(a, b, c, d, mask, n, kept):\n    acc = 0\n    for _ in range(n):\n%s\n    return acc, %s\n" % (
        index,
        "\n".join(body),
        ", ".join(temps),
    )
    return src


def value(bits):
    if bits == 0:
        return 0
    x = rng.getrandbits(bits)
    return -x if rng.random() < 0.25 else x


def digest(x):
    return (x.bit_length(), x % 1000000007, x < 0)


for index in range(150):
    src = program(index)
    scope = {}
    exec(src, scope)
    f = scope["f%d" % index]
    widths = [rng.choice([0, 1, 64, 65, 128, 200, 1000, 4097, 20000]) for _ in range(4)]
    args = [value(w) for w in widths]
    mask = (1 << max(widths + [64])) - 1
    kept = []
    snap = [int(hex(x), 16) for x in args]
    result = f(*args, mask, 25, kept)
    ok = snap == args and all(isinstance(k, int) for k in kept)
    kept_digest = [digest(k) for k in kept[-2:]]
    print(index, ok, [digest(r) for r in result], kept_digest)
