#import <Vision/Vision.h>

// Return only recognized lines and their normalized centers, never the pixels.
char *dd_read_screen(const void *bytes, size_t length, bool fast) {
    @autoreleasepool {
        if (@available(macOS 10.15, *)) {
            NSData *jpeg = [NSData dataWithBytes:bytes length:length];
            VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithData:jpeg options:@{}];
            VNRecognizeTextRequest *request = [VNRecognizeTextRequest new];
            request.recognitionLevel = fast ? VNRequestTextRecognitionLevelFast : VNRequestTextRecognitionLevelAccurate;
            if (![handler performRequests:@[request] error:nil]) return NULL;
            NSMutableArray *lines = [NSMutableArray array];
            for (VNRecognizedTextObservation *item in request.results) {
                VNRecognizedText *text = [item topCandidates:1].firstObject;
                if (!text.string.length) continue;
                [lines addObject:@{@"text":text.string, @"x":@(CGRectGetMidX(item.boundingBox)),
                                   @"y":@(1.0 - CGRectGetMidY(item.boundingBox))}];
                if (lines.count == 200) break;
            }
            NSData *data = [NSJSONSerialization dataWithJSONObject:lines options:0 error:nil];
            NSString *value = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
            return value ? strdup(value.UTF8String) : NULL;
        }
        return NULL;
    }
}
void dd_release_lines(char *lines) { free(lines); }
