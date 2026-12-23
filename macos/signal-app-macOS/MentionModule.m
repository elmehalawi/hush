#import <React/RCTBridgeModule.h>
#import <React/RCTEventEmitter.h>

@interface RCT_EXTERN_MODULE(MentionModule, RCTEventEmitter)

RCT_EXTERN_METHOD(setCandidates:(NSArray *)candidates)
RCT_EXTERN_METHOD(setMentions:(NSString *)text mentions:(NSArray *)mentions)

@end
